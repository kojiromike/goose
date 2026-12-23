use agent_client_protocol::schema::v1::{
    Annotations as AcpAnnotations, CancelNotification, ClientCapabilities, CloseSessionRequest,
    ContentBlock, ContentChunk, EnvVariable, ForkSessionRequest, HttpHeader, ImageContent,
    InitializeRequest, InitializeResponse, ListSessionsRequest, LoadSessionRequest,
    McpCapabilities, McpServer, McpServerHttp, McpServerStdio, NewSessionRequest,
    NewSessionResponse, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, Role as AcpRole, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionId, SessionInfo, SessionModeState, SessionNotification,
    SessionUpdate, SetSessionConfigOptionRequest, SetSessionModeRequest, SetSessionModeResponse,
    StopReason, TextContent, ToolCallContent, ToolCallStatus, ToolKind,
};
use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{Agent, Client, ConnectionTo};
use agent_client_protocol_schema::v1::Usage as AcpUsage;
use agent_client_protocol_schema::v1::AGENT_METHOD_NAMES;
use anyhow::{Context, Result};
use async_stream::try_stream;
use futures::future::BoxFuture;
use oi_kit_providers::conversation::token_usage::{ProviderUsage, Usage};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock as RmcpContent, Role, Tool};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex as TokioMutex};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::acp::activity::{now_ms, AcpActivity, COMPACTION_TITLE};
use crate::acp::handoff::{build_handoff_context_memo, memo_token_budget, prompt_token_cost};
use crate::acp::llm_backend::{
    disable_request, set_provider_request, LlmBackend, LlmBackendKind, LlmBackendState,
};
use crate::acp::steering::{supports_steering, SteeringRequest};
use crate::acp::{map_permission_response, PermissionDecision};
use crate::config::{Config, ExtensionConfig, GooseMode};
use crate::conversation::message::{Message, MessageContent, TOOL_META_EXTERNAL_DISPATCH_KEY};
use crate::conversation::TURN_CONTEXT_TAG;
use crate::permission::permission_confirmation::PrincipalType;
use crate::permission::{Permission, PermissionConfirmation};
use crate::providers::base::{MessageStream, PermissionRouting, Provider};
use crate::subprocess::configure_subprocess;
use crate::token_counter::create_token_counter;
use crate::utils::sanitize_unicode_tags;
use oi_kit_providers::errors::ProviderError;
use oi_kit_providers::model::ModelConfig;
use oi_kit_providers::thinking::{
    ThinkingEffortCapability, ThinkingEffortOption, ThinkingEffortSupport,
};

/// Sentinel: resolved to the actual model name during connect().
pub const ACP_CURRENT_MODEL: &str = "current";

/// Config option id used by agents that advertise a thinking-effort selector
/// without categorizing it as `thought_level`.
const EFFORT_CONFIG_OPTION_ID: &str = "effort";

/// Tool meta naming the subagent (Agent/Task) tool call that made a call.
const TOOL_META_ACP_PARENT_TOOL_CALL_KEY: &str = "goose.acp.parent_tool_call_id";

/// How long to wait for an ACP agent to answer a control-plane request before
/// giving up. These requests are served from the agent's own state, so a
/// healthy one answers in well under a second.
const CHILD_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Error message for a request abandoned because its reply's cancel scope
/// fired. Distinguishes a failed reply from a model the agent declined.
const REPLY_CANCELLED: &str = "reply cancelled";

/// `session/load` replays the whole conversation into the agent, which is slow
/// for a long session, so it gets a far more generous bound than the other
/// control-plane requests.
const CHILD_LOAD_SESSION_TIMEOUT: Duration = Duration::from_secs(300);

/// Session request param holding the selected thinking effort.
pub(super) const THINKING_EFFORT_PARAM: &str = "thinking_effort";

/// Bound on the ACP startup handshake (`initialize`, `session/new`).
///
/// The adapter's child process is owned by the client-loop thread, so an unanswered startup
/// request wedges that thread and keeps the process alive however the caller disposes of its
/// `connect()` future. Failing the request instead lets the loop unwind to `run_with_child`,
/// which kills the child. Generous enough for a cold adapter start; this is a wedge backstop,
/// not a latency budget.
///
/// It has to clear the desktop `node` shim's own worst case. An adapter invoked as
/// `#!/usr/bin/env node` resolves through `Resources/bin/node`, which serializes hermit setup
/// on a mkdir lock and waits up to 300s before reclaiming an orphaned one
/// (`ui/desktop/src/bin/node-setup-common.sh`). Timing out inside that window would SIGKILL the
/// shim mid-wait, and since the shim releases its lock from a `trap ... EXIT` that SIGKILL
/// skips, every later start would inherit the orphaned lock — turning a stall that recovers on
/// its own into a permanent failure.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(360);

/// How long an empty-looking turn waits for message chunks that trail the
/// prompt response before it is declared empty.
const LATE_CHUNK_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

pub struct AcpProviderConfig {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub work_dir: PathBuf,
    pub mcp_servers: Vec<McpServer>,
    pub session_mode_id: Option<String>,
    pub session_config_options: Vec<(String, String)>,
    /// Config option id used to select the model (e.g. `"model"`). When set, the
    /// provider re-applies this option from the per-completion `ModelConfig`
    /// whenever the active session model changes.
    pub model_config_option_id: Option<String>,
    pub mode_mapping: HashMap<GooseMode, Vec<String>>,
    /// Backend the agent's API traffic should reach, applied with `providers/set`
    /// before the first session. `None` leaves the agent on its own routing.
    pub llm_backend: Option<LlmBackend>,
    /// Backend `env` was built for. A backend the agent has to be started with
    /// is fixed for the life of the child, so this is what the session bills
    /// even after the saved selection moves on.
    pub spawn_backend: Option<LlmBackendKind>,
    pub notification_callback: Option<Arc<dyn Fn(SessionNotification) + Send + Sync>>,
    /// Ask the agent for command output and exits in `_meta.terminal_output`
    /// and `_meta.terminal_exit`. It reports the end of a background command
    /// no other way, but it stops sending that output in `content`.
    pub negotiate_terminal_output: bool,
}

enum ClientRequest {
    NewSession {
        response_tx: oneshot::Sender<Result<NewSessionResponse>>,
    },
    LoadSession {
        session_id: SessionId,
        response_tx: oneshot::Sender<Result<NewSessionResponse>>,
    },
    CloseSession {
        session_id: SessionId,
    },
    /// Copy `session_id`'s transcript up to and including the agent message
    /// `message_id` into a new session, which becomes the active one.
    ForkSession {
        session_id: SessionId,
        message_id: String,
        response_tx: oneshot::Sender<Result<NewSessionResponse>>,
    },
    ListSessions {
        cwd: Option<PathBuf>,
        response_tx: oneshot::Sender<Result<Vec<SessionInfo>>>,
    },
    SetMode {
        session_id: SessionId,
        mode_id: String,
        response_tx: oneshot::Sender<Result<()>>,
    },
    SetConfigOption {
        session_id: SessionId,
        config_id: String,
        value: String,
        /// `Some(epoch)` when this option is applied as part of a reply's
        /// pre-prompt setup, so the client loop can skip it — or stop awaiting
        /// it — once that reply is cancelled, instead of leaving the serial
        /// loop blocked on a slow backend with later prompts queued behind it.
        /// `None` for out-of-band updates (mode/config changes), which are not
        /// tied to a reply and always run.
        cancel_epoch: Option<u64>,
        response_tx: oneshot::Sender<Result<()>>,
    },
    Prompt {
        session_id: SessionId,
        content: Vec<ContentBlock>,
        /// Value of `cancel_epoch` when this prompt was enqueued. The client
        /// loop suppresses the prompt if a cancel has since been recorded for
        /// this epoch, even when it is handled after a newer reply started.
        cancel_epoch: u64,
        /// Whether this prompt claimed the one-shot handoff context. If the
        /// client loop suppresses the prompt, it rolls the claim back so the
        /// next prompt still carries the context the backend never received.
        claimed_handoff: bool,
        response_tx: mpsc::Sender<AcpUpdate>,
    },
    SetLlmBackend {
        backend: Option<LlmBackend>,
        response_tx: oneshot::Sender<Result<()>>,
    },
}

enum SetConfigOptionOutcome {
    Applied,
    Rejected(anyhow::Error),
}

// tokio I/O handles can't move between runtimes, so the child process must be
// spawned inside the OS thread. This closure lets start() share all other logic.
type ClientLoopFn = Box<
    dyn FnOnce(
            AcpClientLoop,
            mpsc::Receiver<ClientRequest>,
            oneshot::Sender<Result<InitializeResponse>>,
            oneshot::Receiver<()>,
        ) -> BoxFuture<'static, ()>
        + Send,
>;

struct ClientLoopGuard {
    tx: Option<mpsc::Sender<ClientRequest>>,
    cancel_tx: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ClientLoopGuard {
    fn drop(&mut self) {
        if let Some(cancel_tx) = self.cancel_tx.take() {
            let _ = cancel_tx.send(());
        }
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            std::thread::spawn(move || {
                if let Err(error) = thread.join() {
                    tracing::debug!("AcpClientLoop thread panicked: {error:?}");
                }
            });
        }
    }
}

#[derive(Debug)]
enum AcpUpdate {
    /// A reply chunk and the agent's id for the message it belongs to.
    Text(TextContent, Option<String>),
    Thought(String, Option<String>),
    ToolCallStart {
        id: String,
        name: String,
        kind: ToolKind,
        raw_input: Option<serde_json::Value>,
        parent_tool_call_id: Option<String>,
    },
    ToolCallComplete {
        id: String,
        raw_output: Option<serde_json::Value>,
        content: Option<Vec<ToolCallContent>>,
        is_error: bool,
        parent_tool_call_id: Option<String>,
        compaction: bool,
    },
    PermissionRequest {
        request: Box<RequestPermissionRequest>,
        response_tx: oneshot::Sender<RequestPermissionResponse>,
    },
    /// A user message the agent took into this turn through `_session/steering`.
    Steered(Message),
    Complete(StopReason, Option<AcpUsage>),
    Error(agent_client_protocol::Error),
}

/// The update channel of the prompt the client loop sent last. It stays
/// registered after that prompt ends; see [`deliver_or_publish`].
type PromptResponseSender = Arc<Mutex<Option<mpsc::Sender<AcpUpdate>>>>;

/// The token count to record as a turn's total. goose shows a session's total as
/// how full its context window is, but an ACP agent reports a turn's total as the
/// sum over every model request in the turn, which re-counts the whole context
/// once per tool call. Prefer the agent's own context reading when it has sent one.
fn context_tokens(context_used: &AtomicU64, turn_total_tokens: u64) -> i64 {
    let used = match context_used.load(Ordering::Relaxed) {
        0 => turn_total_tokens,
        used => used,
    };
    i64::try_from(used).unwrap_or(i64::MAX)
}

/// Whether dropping the handoff memo could plausibly change the outcome. An agent that
/// rejected the very first update has told us nothing except that it disliked the prompt,
/// and the memo is the only part we added — but a spent account or a missing credential
/// says nothing about the prompt at all, so retrying would burn the single fallback the
/// session gets and consume a memo the agent never actually refused.
fn retry_without_memo_could_help(error: &agent_client_protocol::Error) -> bool {
    if error.code == agent_client_protocol::schema::v1::ErrorCode::AuthRequired {
        return false;
    }
    error
        .data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(serde_json::Value::as_str)
        != Some(crate::acp::CREDITS_EXHAUSTED_REASON)
}

/// The agent's session transcript no longer fits its model's context window.
/// claude-agent-acp reports this with the SDK's generic `invalid_request`
/// errorKind, so the message text is the only discriminator; `context_exhausted`
/// is accepted for agents that send a categorical kind.
fn is_context_exhausted_error(error: &agent_client_protocol::Error) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("errorKind"))
        .and_then(serde_json::Value::as_str)
        == Some("context_exhausted")
        || error
            .to_string()
            .to_lowercase()
            .contains("prompt is too long")
}

/// Wait for an ACP agent to answer a control-plane request, giving up after
/// `timeout`.
///
/// The prompt stream is deliberately not bounded this way — a turn legitimately
/// runs for as long as the model needs — but these requests are answered from
/// the agent's own state and returning nothing means the agent is wedged.
/// Waiting forever on one strands the caller with no error to report: `stream`
/// issues several before the first token, so an agent that stops answering
/// leaves the desktop showing a run that never ends and never fails.
async fn await_child_response<T>(
    response_rx: oneshot::Receiver<T>,
    method: &str,
    timeout: Duration,
) -> Result<T> {
    tokio::time::timeout(timeout, response_rx)
        .await
        .with_context(|| {
            format!(
                "ACP agent did not answer {method} within {}s",
                timeout.as_secs()
            )
        })?
        .with_context(|| format!("ACP agent dropped the {method} request"))
}

fn provider_error_from_acp(error: agent_client_protocol::Error) -> ProviderError {
    if error.code == agent_client_protocol::schema::v1::ErrorCode::AuthRequired {
        ProviderError::Authentication(error.to_string())
    } else {
        ProviderError::RequestFailed(error.to_string())
    }
}

/// Per-tool-call buffer for accumulating ACP ToolCallUpdate fields across
/// non-terminal updates, drained on the terminal status update.
#[derive(Debug, Default)]
struct AccumulatedToolCall {
    raw_output: Option<serde_json::Value>,
    content: Vec<ToolCallContent>,
    terminal_output: String,
    /// An announcement held back because the agent had not finished streaming
    /// the call's input when it made it. See [`PendingToolCallStart`].
    pending_start: Option<PendingToolCallStart>,
    /// Remembered from the call's announcement so its result stays attributed
    /// even if a later update omits the meta.
    parent_tool_call_id: Option<String>,
    /// Whether the call is the agent compacting its conversation. The title
    /// that says so is only on the announcement, so it is remembered here for
    /// the result.
    compaction: bool,
}

impl AccumulatedToolCall {
    /// The call's content, with terminal output as the code block the agent
    /// sends to a client that did not negotiate terminals.
    fn into_result_parts(
        mut self,
    ) -> (
        Option<serde_json::Value>,
        Option<Vec<ToolCallContent>>,
        Option<String>,
    ) {
        let output = self.terminal_output.trim_end();
        if !output.is_empty() {
            self.content
                .push(ToolCallContent::from(ContentBlock::Text(TextContent::new(
                    format!("```console\n{output}\n```"),
                ))));
        }
        let content = (!self.content.is_empty()).then_some(self.content);
        (self.raw_output, content, self.parent_tool_call_id)
    }
}

fn terminal_output_data(meta: Option<&agent_client_protocol::schema::v1::Meta>) -> Option<&str> {
    meta?.get("terminal_output")?.get("data")?.as_str()
}

/// The Agent/Task tool call of the subagent that made this call, if any.
///
/// claude-agent-acp reports a subagent's tool calls on the parent session and
/// marks each one with `_meta.claudeCode.parentToolUseId`. A background
/// subagent keeps making them while the main agent streams its reply, so they
/// must not be read as the main turn moving on to a tool.
fn subagent_parent_tool_call_id(
    meta: Option<&agent_client_protocol::schema::v1::Meta>,
) -> Option<String> {
    meta?
        .get("claudeCode")?
        .get("parentToolUseId")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// A tool call the agent has announced but that goose has not shown yet.
///
/// claude-acp announces a call at `content_block_start`, when the input is
/// still streaming: `raw_input` is `{}` and the title is the placeholder the
/// agent derives from an empty input — every Bash call is "Terminal", every
/// read is "Read File". The real title and input arrive moments later in a
/// refining `tool_call_update`. goose renders a tool call from the
/// `tool_request` message it emits once, and a message's content cannot be
/// revised afterwards, so announcing eagerly means the card is stuck saying
/// nothing for the whole run. Holding the announcement for the refinement
/// trades a fraction of a second of "something started" for a card that says
/// what is running.
#[derive(Debug)]
struct PendingToolCallStart {
    name: String,
    kind: ToolKind,
    raw_input: Option<serde_json::Value>,
    parent_tool_call_id: Option<String>,
}

impl PendingToolCallStart {
    /// Whether the announcement says anything yet. An absent or empty input
    /// object is the signature of one made mid-stream.
    fn is_described(&self) -> bool {
        matches!(&self.raw_input, Some(serde_json::Value::Object(args)) if !args.is_empty())
    }

    fn refine(&mut self, fields: &agent_client_protocol::schema::v1::ToolCallUpdateFields) {
        if let Some(title) = fields.title.clone() {
            self.name = title;
        }
        if let Some(kind) = fields.kind {
            self.kind = kind;
        }
        if let Some(raw_input) = fields.raw_input.clone() {
            self.raw_input = Some(raw_input);
        }
    }

    fn into_update(self, id: String) -> AcpUpdate {
        AcpUpdate::ToolCallStart {
            id,
            name: self.name,
            kind: self.kind,
            raw_input: self.raw_input,
            parent_tool_call_id: self.parent_tool_call_id,
        }
    }
}

/// The single ACP session backing this provider instance.
#[derive(Clone)]
struct AcpSession {
    id: SessionId,
    response: NewSessionResponse,
}

struct HandoffContextClaim {
    first_prompt: bool,
    include_context: bool,
}

struct HandoffContextClaimGuard {
    handoff_context_sent: Arc<AtomicBool>,
    pending: bool,
}

impl HandoffContextClaimGuard {
    fn new(handoff_context_sent: Arc<AtomicBool>, first_prompt: bool) -> Self {
        Self {
            handoff_context_sent,
            pending: first_prompt,
        }
    }

    fn commit(&mut self) {
        self.pending = false;
    }

    fn rollback(&mut self) {
        if self.pending {
            self.handoff_context_sent.store(false, Ordering::Release);
            self.pending = false;
        }
    }
}

impl Drop for HandoffContextClaimGuard {
    fn drop(&mut self) {
        if self.pending {
            self.handoff_context_sent.store(false, Ordering::Release);
        }
    }
}

#[derive(Clone)]
struct AcpEffortState {
    capability: Arc<Mutex<Option<ThinkingEffortCapability>>>,
    updates: watch::Sender<ThinkingEffortSupport>,
}

impl AcpEffortState {
    fn new() -> Self {
        let (updates, _) = watch::channel(ThinkingEffortSupport::Unsupported);
        Self {
            capability: Arc::new(Mutex::new(None)),
            updates,
        }
    }
}

#[derive(Clone)]
struct AcpSessionState {
    active_id: Arc<Mutex<Option<SessionId>>>,
    effort: AcpEffortState,
    activity: AcpActivity,
}

impl AcpSessionState {
    fn new(effort: AcpEffortState, activity: AcpActivity) -> Self {
        Self {
            active_id: Arc::new(Mutex::new(None)),
            effort,
            activity,
        }
    }
}

type OutOfBandMessageCallback = Arc<dyn Fn(Message) + Send + Sync>;

/// Turns assistant content that arrives while no turn is consuming updates into
/// standalone messages. The ACP backend can resume itself after its turn ended —
/// reporting on a build it was told to wait for, say — and that content has no
/// reply stream left to ride on.
#[derive(Clone, Default)]
struct OutOfBandMessagePublisher {
    callback: Arc<Mutex<Option<OutOfBandMessageCallback>>>,
    run: Arc<Mutex<OutOfBandRun>>,
}

/// Stable id+timestamp per contiguous run, so Desktop and session replay both
/// coalesce a run's chunks into one bubble.
#[derive(Default)]
struct OutOfBandRun {
    text: Option<TextRun>,
    thought: Option<TextRun>,
}

impl OutOfBandMessagePublisher {
    fn set_callback(&self, callback: OutOfBandMessageCallback) {
        *self.callback.lock().unwrap() = Some(callback);
    }

    /// Ends the current run so content published on either side of a turn is
    /// not coalesced into a single message spanning it.
    fn end_run(&self) {
        *self.run.lock().unwrap() = OutOfBandRun::default();
    }

    /// Assistant content and the agent's own tool calls have an out-of-band
    /// representation; a permission request does not, because it needs a live
    /// turn to carry the user's answer back.
    ///
    /// Tool calls are safe to publish precisely because the agent ran them
    /// itself: [`acp_tool_request_message`] marks them external_dispatch, so
    /// they are a record of work already done rather than work to dispatch.
    fn publish(&self, update: AcpUpdate) {
        let Some(callback) = self.callback.lock().unwrap().clone() else {
            return;
        };
        let message = match update {
            AcpUpdate::Text(text, message_id) => {
                let (id, created) =
                    continue_text_run(&mut self.run.lock().unwrap().text, message_id.as_deref());
                acp_text_update_message(text, id, created).with_provider_message_id(message_id)
            }
            AcpUpdate::Thought(text, message_id) => {
                let (id, created) =
                    continue_text_run(&mut self.run.lock().unwrap().thought, message_id.as_deref());
                acp_thought_update_message(text, id, created, message_id)
            }
            // A tool call interrupts any text run, exactly as it does in a
            // live turn, so following text starts its own message.
            AcpUpdate::ToolCallStart {
                id,
                name,
                kind,
                raw_input,
                parent_tool_call_id,
            } => {
                if parent_tool_call_id.is_none() {
                    self.end_run();
                }
                acp_tool_request_message(id, name, kind, raw_input, parent_tool_call_id)
            }
            AcpUpdate::ToolCallComplete {
                id,
                raw_output,
                content,
                is_error,
                parent_tool_call_id,
                compaction,
            } => {
                if parent_tool_call_id.is_none() {
                    self.end_run();
                }
                acp_tool_response_message(id, raw_output, content, is_error, compaction)
            }
            _ => return,
        };
        callback(message);
    }
}

/// Hands an update to the turn consuming updates, or publishes it as a
/// standalone message once no turn can take it.
///
/// A failed send is the signal rather than a separate turn-active flag: the
/// sender stays registered between turns, so only the receiver's presence says
/// whether a turn can still take content, and testing it by sending makes the
/// two outcomes exclusive. A chunk racing the end of a turn is delivered to
/// that turn as long as the stream is still reading, and published only once
/// the stream is gone.
///
/// Before the first prompt there is no sender at all, and nothing to be out of
/// band of: a resumed session replays its entire conversation as updates, and
/// goose already holds those messages.
async fn deliver_or_publish(
    tx: Option<&mpsc::Sender<AcpUpdate>>,
    publisher: &OutOfBandMessagePublisher,
    update: AcpUpdate,
) {
    let Some(tx) = tx else {
        return;
    };
    if let Err(mpsc::error::SendError(update)) = tx.send(update).await {
        publisher.publish(update);
    }
}

pub struct AcpProvider {
    name: String,
    goose_mode: Arc<Mutex<GooseMode>>,
    mode_mapping: HashMap<GooseMode, Vec<String>>,

    /// Replaced wholesale by `reset_context()`, which starts a fresh agent-side
    /// session so `/clear` discards the history the agent is holding.
    session: Arc<Mutex<AcpSession>>,

    pending_confirmations:
        Arc<TokioMutex<HashMap<String, oneshot::Sender<PermissionConfirmation>>>>,
    pending_tool_updates: Arc<Mutex<HashMap<String, AccumulatedToolCall>>>,
    /// True after the first ACP prompt completes with the handoff context committed.
    /// Failed or abandoned first prompts reset this so the next prompt can retry it.
    /// Shared with the client loop so a suppressed (cancelled-before-send) first
    /// prompt can roll back the claim it made.
    handoff_context_sent: Arc<AtomicBool>,
    /// Latest `size` reported by the ACP server in a `session/update` →
    /// `usage_update` notification. 0 means no real update has arrived yet.
    context_size: Arc<AtomicU64>,
    /// Latest `used` from the same notification: the tokens in the agent's
    /// context window after its most recent request. 0 means none has arrived.
    context_used: Arc<AtomicU64>,
    /// Set when the agent rejected a prompt because its session transcript no
    /// longer fits the model's context window. The next `stream()` call
    /// abandons the exhausted backend session and starts a fresh one, so the
    /// bounded handoff memo can rebuild context from goose's own history.
    session_exhausted: Arc<AtomicBool>,
    out_of_band_publisher: OutOfBandMessagePublisher,

    /// Config option id used to select the model, if this agent supports it.
    model_config_option_id: Option<String>,
    /// Model currently applied via `model_config_option_id`, used to avoid
    /// redundant `SetConfigOption` calls.
    applied_model: Arc<Mutex<Option<String>>>,
    /// Model setups the client loop has sent but not yet seen answered; the
    /// next prompt waits for them so the backend is not left on a
    /// cancel-abandoned model while that prompt runs.
    model_setups_in_flight: Arc<ModelSetupsInFlight>,

    /// The agent's thinking-effort config option, mirrored from every
    /// config-options payload it sends. `None` means the agent offers no effort
    /// selector for its current model. Its `current` value doubles as the
    /// redundant-send guard: unlike a goose-side cache of the last applied
    /// value, it tracks the agent resetting its own effort (e.g. on a model
    /// switch), so the persisted value is re-applied when that happens.
    effort: AcpEffortState,
    /// What the agent's own updates say about its progress; see [`AcpActivity`].
    activity: AcpActivity,
    /// Current cancel epoch, bumped by `begin_cancel_scope()` when a new
    /// reply begins. Prompts capture it at enqueue time; each reply's cancel
    /// forwarder passes its own epoch back through `cancel()`.
    cancel_epoch: Arc<AtomicU64>,
    /// Epochs for which `cancel()` has fired. The client loop suppresses (or
    /// re-cancels) any prompt whose captured epoch is in here: a cancel that
    /// fired before the prompt reached the wire would otherwise be ignored by
    /// the backend as targeting no active run, and the prompt would start with
    /// its only cancel already spent. Keying by epoch keeps a stale queued
    /// prompt cancelled even when it is handled after a newer reply has
    /// already begun. Each epoch is recorded on its own rather than as a
    /// high-water mark, because prompts from different replies can sit in the
    /// queue together and cancelling a later one says nothing about an earlier
    /// one that is still live.
    cancelled_scopes: Arc<Mutex<HashSet<u64>>>,
    /// Epoch of the prompt currently in flight on the backend (0 = none).
    /// The client loop sets it around `session/prompt`; `cancel()` only sends
    /// the wire notification when the in-flight prompt belongs to the scope
    /// being cancelled, so a stale forwarder from a finished reply can never
    /// cancel a newer reply's active run.
    active_prompt_epoch: Arc<AtomicU64>,
    /// Woken whenever a scope is cancelled, so the client loop can stop
    /// awaiting an in-flight pre-prompt request the moment its reply is
    /// cancelled rather than only noticing between requests.
    cancel_notify: Arc<tokio::sync::Notify>,

    /// Whether the agent advertised the `providers` capability, i.e. whether the
    /// backend can be chosen at all.
    supports_llm_backends: bool,
    /// Backend currently applied with `providers/set`. `None` is the agent's own
    /// routing.
    llm_backend: Mutex<Option<LlmBackend>>,
    /// Backend the child process was started for, from [`AcpProviderConfig`].
    spawn_backend: Option<LlmBackendKind>,

    tx: Option<mpsc::Sender<ClientRequest>>,
    cancel_tx: Option<oneshot::Sender<()>>,
    loop_thread: Option<JoinHandle<()>>,

    /// Connection handle to the ACP agent, populated once the client loop has
    /// connected. Used to send `session/cancel` out-of-band — the serial
    /// request loop is blocked awaiting the in-flight prompt response, so a
    /// cancel routed through `tx` could not be delivered until the turn it is
    /// meant to interrupt has already finished.
    agent_cx: Arc<OnceLock<ConnectionTo<Agent>>>,
    /// Whether the agent accepts `_session/steering`.
    supports_steering: bool,
    /// The running prompt's update channel, shared with the client loop so a
    /// steer the agent accepted lands in that prompt's stream in order.
    prompt_response_tx: PromptResponseSender,
}

impl std::fmt::Debug for AcpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProvider")
            .field("name", &self.name)
            .finish()
    }
}

fn spawn_client_loop(fut: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build ACP client runtime");
        rt.block_on(fut)
    })
}

fn transport_loop(
    transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
) -> ClientLoopFn {
    Box::new(move |cl, mut rx, init_tx, mut cancel_rx| {
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {}
                result = cl.run(transport, &mut rx, init_tx) => {
                    if let Err(e) = result {
                        tracing::error!("ACP protocol error: {e}");
                    }
                }
            }
        })
    })
}

fn subprocess_loop() -> ClientLoopFn {
    Box::new(|cl, rx, init_tx, mut cancel_rx| {
        Box::pin(async move {
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {}
                _ = cl.spawn(rx, init_tx) => {}
            }
        })
    })
}

/// An initialized ACP connection that has not established a session yet.
/// Keeping the two apart lets callers query the agent — `session/list` — without
/// leaving a throwaway session behind on the agent side.
struct AcpConnection {
    goose_mode: Arc<Mutex<GooseMode>>,
    mode_mapping: HashMap<GooseMode, Vec<String>>,
    model_config_option_id: Option<String>,
    applied_model: Arc<Mutex<Option<String>>>,
    model_setups_in_flight: Arc<ModelSetupsInFlight>,
    handoff_context_sent: Arc<AtomicBool>,
    pending_tool_updates: Arc<Mutex<HashMap<String, AccumulatedToolCall>>>,
    context_size: Arc<AtomicU64>,
    context_used: Arc<AtomicU64>,
    out_of_band_publisher: OutOfBandMessagePublisher,
    effort: AcpEffortState,
    /// What the agent's own updates say about its progress; see [`AcpActivity`].
    activity: AcpActivity,
    supports_llm_backends: bool,
    llm_backend: Option<LlmBackend>,
    spawn_backend: Option<LlmBackendKind>,
    cancelled_scopes: Arc<Mutex<HashSet<u64>>>,
    active_prompt_epoch: Arc<AtomicU64>,
    cancel_notify: Arc<tokio::sync::Notify>,
    agent_cx: Arc<OnceLock<ConnectionTo<Agent>>>,
    supports_steering: bool,
    prompt_response_tx: PromptResponseSender,
    tx: mpsc::Sender<ClientRequest>,
    cancel_tx: oneshot::Sender<()>,
    loop_thread: JoinHandle<()>,
}

impl AcpConnection {
    async fn connect(
        goose_mode: GooseMode,
        config: AcpProviderConfig,
        run: ClientLoopFn,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel(32);
        let (init_tx, init_rx) = oneshot::channel();
        let mode_mapping = config.mode_mapping.clone();
        let model_config_option_id = config.model_config_option_id.clone();
        let llm_backend = config.llm_backend.clone();
        let spawn_backend = config.spawn_backend;
        let applied_model = Arc::new(Mutex::new(config.model_config_option_id.as_ref().and_then(
            |id| {
                config
                    .session_config_options
                    .iter()
                    .find(|(opt_id, _)| opt_id == id)
                    .map(|(_, value)| value.clone())
            },
        )));
        let model_setups_in_flight: Arc<ModelSetupsInFlight> = Arc::default();
        let goose_mode = Arc::new(Mutex::new(goose_mode));
        let pending_tool_updates: Arc<Mutex<HashMap<String, AccumulatedToolCall>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let context_size = Arc::new(AtomicU64::new(0));
        let context_used = Arc::new(AtomicU64::new(0));
        let out_of_band_publisher = OutOfBandMessagePublisher::default();
        let effort = AcpEffortState::new();
        let activity = AcpActivity::default();
        let agent_cx: Arc<OnceLock<ConnectionTo<Agent>>> = Arc::new(OnceLock::new());
        let cancelled_scopes: Arc<Mutex<HashSet<u64>>> = Arc::new(Mutex::new(HashSet::new()));
        let active_prompt_epoch = Arc::new(AtomicU64::new(0));
        let handoff_context_sent = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let prompt_response_tx: PromptResponseSender = Arc::new(Mutex::new(None));
        let client_loop = AcpClientLoop::new(
            config,
            goose_mode.clone(),
            prompt_response_tx.clone(),
            pending_tool_updates.clone(),
            context_size.clone(),
            context_used.clone(),
            out_of_band_publisher.clone(),
            effort.clone(),
            activity.clone(),
            agent_cx.clone(),
            cancelled_scopes.clone(),
            active_prompt_epoch.clone(),
            handoff_context_sent.clone(),
            cancel_notify.clone(),
            applied_model.clone(),
            model_setups_in_flight.clone(),
        );
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let loop_thread = spawn_client_loop(run(client_loop, rx, init_tx, cancel_rx));
        let mut client_loop_guard = ClientLoopGuard {
            tx: Some(tx),
            cancel_tx: Some(cancel_tx),
            thread: Some(loop_thread),
        };

        let init_response = init_rx
            .await
            .context("ACP client initialization cancelled")??;
        let supports_llm_backends = init_response.agent_capabilities.providers.is_some();
        let supports_steering = supports_steering(&init_response);

        Ok(Self {
            goose_mode,
            mode_mapping,
            model_config_option_id,
            applied_model,
            model_setups_in_flight,
            handoff_context_sent,
            pending_tool_updates,
            context_size,
            context_used,
            out_of_band_publisher,
            effort,
            activity,
            supports_llm_backends,
            llm_backend,
            spawn_backend,
            cancelled_scopes,
            active_prompt_epoch,
            cancel_notify,
            agent_cx,
            supports_steering,
            prompt_response_tx,
            tx: client_loop_guard.tx.take().unwrap(),
            cancel_tx: client_loop_guard.cancel_tx.take().unwrap(),
            loop_thread: client_loop_guard.thread.take().unwrap(),
        })
    }

    async fn open_session(&self, resume: Option<SessionId>) -> Result<AcpSession> {
        let (response_tx, response_rx) = oneshot::channel();
        let request = match resume {
            Some(session_id) => ClientRequest::LoadSession {
                session_id,
                response_tx,
            },
            None => ClientRequest::NewSession { response_tx },
        };
        self.tx
            .send(request)
            .await
            .context("ACP client is unavailable")?;
        let response = response_rx
            .await
            .context("ACP session creation cancelled")??;

        Ok(AcpSession {
            id: response.session_id.clone(),
            response,
        })
    }

    async fn list_sessions(&self, cwd: Option<PathBuf>) -> Result<Vec<SessionInfo>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(ClientRequest::ListSessions { cwd, response_tx })
            .await
            .context("ACP client is unavailable")?;
        response_rx.await.context("ACP request cancelled")?
    }

    /// Closes the request channel and waits for the client loop to wind down,
    /// which terminates the agent subprocess.
    async fn shutdown(self) {
        let _ = self.cancel_tx.send(());
        drop(self.tx);
        let loop_thread = self.loop_thread;
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || loop_thread.join()).await {
            tracing::debug!("AcpClientLoop thread panicked: {e:?}");
        }
    }

    fn into_provider(self, name: String, session: AcpSession) -> AcpProvider {
        AcpProvider {
            name,
            goose_mode: self.goose_mode,
            mode_mapping: self.mode_mapping,
            session: Arc::new(Mutex::new(session)),
            pending_confirmations: Arc::new(TokioMutex::new(HashMap::new())),
            pending_tool_updates: self.pending_tool_updates,
            handoff_context_sent: self.handoff_context_sent,
            context_size: self.context_size,
            context_used: self.context_used,
            session_exhausted: Arc::new(AtomicBool::new(false)),
            out_of_band_publisher: self.out_of_band_publisher,
            model_config_option_id: self.model_config_option_id,
            applied_model: self.applied_model,
            model_setups_in_flight: self.model_setups_in_flight,
            effort: self.effort,
            activity: self.activity,
            supports_llm_backends: self.supports_llm_backends,
            llm_backend: Mutex::new(self.llm_backend),
            spawn_backend: self.spawn_backend,
            cancel_epoch: Arc::new(AtomicU64::new(1)),
            cancelled_scopes: self.cancelled_scopes,
            active_prompt_epoch: self.active_prompt_epoch,
            cancel_notify: self.cancel_notify,
            agent_cx: self.agent_cx,
            supports_steering: self.supports_steering,
            prompt_response_tx: self.prompt_response_tx,
            tx: Some(self.tx),
            cancel_tx: Some(self.cancel_tx),
            loop_thread: Some(self.loop_thread),
        }
    }
}

impl AcpProvider {
    pub async fn connect(
        name: String,
        goose_mode: GooseMode,
        config: AcpProviderConfig,
    ) -> Result<Self> {
        Self::start(name, goose_mode, config, None, subprocess_loop()).await
    }

    /// Connects and resumes an existing session on the ACP agent instead of
    /// creating a new one, so the agent keeps its own prior context.
    ///
    /// The agent replays the loaded conversation as `session/update`
    /// notifications; those are only surfaced when the provider was built with
    /// a `notification_callback`.
    pub async fn connect_resuming(
        name: String,
        goose_mode: GooseMode,
        config: AcpProviderConfig,
        session_id: impl Into<SessionId>,
    ) -> Result<Self> {
        Self::start(
            name,
            goose_mode,
            config,
            Some(session_id.into()),
            subprocess_loop(),
        )
        .await
    }

    #[doc(hidden)]
    pub async fn connect_with_transport(
        name: String,
        goose_mode: GooseMode,
        config: AcpProviderConfig,
        transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
        resume: Option<SessionId>,
    ) -> Result<Self> {
        Self::start(name, goose_mode, config, resume, transport_loop(transport)).await
    }

    /// Lists the sessions an ACP agent already has on disk, without
    /// establishing one. Connecting normally creates a session, which would
    /// then show up in the very list being enumerated, so this spawns the
    /// agent, queries it, and shuts the connection down again.
    pub async fn query_sessions(
        config: AcpProviderConfig,
        cwd: Option<PathBuf>,
    ) -> Result<Vec<SessionInfo>> {
        Self::query(config, cwd, subprocess_loop()).await
    }

    #[doc(hidden)]
    pub async fn query_sessions_with_transport(
        config: AcpProviderConfig,
        cwd: Option<PathBuf>,
        transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
    ) -> Result<Vec<SessionInfo>> {
        Self::query(config, cwd, transport_loop(transport)).await
    }

    async fn query(
        config: AcpProviderConfig,
        cwd: Option<PathBuf>,
        run: ClientLoopFn,
    ) -> Result<Vec<SessionInfo>> {
        let connection = AcpConnection::connect(GooseMode::default(), config, run).await?;
        let sessions = connection.list_sessions(cwd).await;
        connection.shutdown().await;
        sessions
    }

    async fn start(
        name: String,
        goose_mode: GooseMode,
        config: AcpProviderConfig,
        resume: Option<SessionId>,
        run: ClientLoopFn,
    ) -> Result<Self> {
        let connection = AcpConnection::connect(goose_mode, config, run).await?;
        let session = connection.open_session(resume).await?;
        Ok(connection.into_provider(name, session))
    }

    /// The agent-side session this provider is bound to. Callers persist this
    /// to resume the same session later.
    pub fn session_id(&self) -> SessionId {
        self.acp_session_id()
    }

    fn acp_session_id(&self) -> SessionId {
        self.session().id
    }

    fn session(&self) -> AcpSession {
        self.session
            .lock()
            .expect("ACP session lock poisoned")
            .clone()
    }

    /// Whether the agent lets its client choose which LLM backend it talks to.
    pub fn supports_llm_backends(&self) -> bool {
        self.supports_llm_backends
    }

    pub fn llm_backend(&self) -> Option<LlmBackend> {
        self.llm_backend.lock().unwrap().clone()
    }

    /// The backend this agent's traffic reaches right now. Routing installed
    /// over the wire replaces what the agent was started for; a backend the
    /// agent had to be started with survives, because nothing since could have
    /// moved it.
    pub fn llm_backend_in_use(&self) -> Option<LlmBackendKind> {
        self.llm_backend()
            .map(|backend| backend.kind())
            .or(self.spawn_backend)
    }

    /// Route the agent's API traffic to `backend`, or hand routing back to the
    /// agent with `None`. claude-agent-acp waits for any running turn and then
    /// recreates its open sessions against the new backend, so this is safe to
    /// call mid-conversation.
    pub async fn switch_llm_backend(&self, backend: Option<LlmBackend>) -> Result<()> {
        if !self.supports_llm_backends {
            return Err(anyhow::anyhow!(
                "{} does not support choosing an LLM backend",
                self.name
            ));
        }

        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::SetLlmBackend {
                backend: backend.clone(),
                response_tx,
            })
            .await
            .context("ACP client is unavailable")?;
        response_rx
            .await
            .context("ACP backend switch cancelled")??;
        *self.llm_backend.lock().unwrap() = backend;

        // The agent recreates each open session's query against the new
        // backend, and the fresh query has no model pinned — it falls back to
        // whatever the harness itself defaults to. Forget what was applied so
        // the next prompt re-sends it, even though the model has not changed.
        if let Ok(mut applied) = self.applied_model.lock() {
            *applied = None;
        }
        Ok(())
    }

    async fn load_session(&self, session_id: SessionId) -> Result<AcpSession> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::LoadSession {
                session_id,
                response_tx,
            })
            .await
            .context("ACP client is unavailable")?;
        let response =
            await_child_response(response_rx, "session/load", CHILD_LOAD_SESSION_TIMEOUT).await??;
        Ok(AcpSession {
            id: response.session_id.clone(),
            response,
        })
    }

    async fn fork_session(&self, session_id: SessionId, message_id: String) -> Result<AcpSession> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::ForkSession {
                session_id,
                message_id,
                response_tx,
            })
            .await
            .context("ACP client is unavailable")?;
        let response =
            await_child_response(response_rx, "session/fork", CHILD_LOAD_SESSION_TIMEOUT).await??;
        Ok(AcpSession {
            id: response.session_id.clone(),
            response,
        })
    }

    /// Make `session`, which already holds its history agent-side, the one
    /// goose prompts against, and release the session it replaces.
    async fn switch_to_existing_history(&self, session: AcpSession) {
        let previous_session_id = std::mem::replace(&mut *self.session.lock().unwrap(), session).id;
        // The new session runs a fresh query with no model pinned, so whatever
        // `apply_model_if_changed` last sent no longer holds. Forget it, or the
        // redundant-send guard suppresses the re-pin and the agent answers on
        // its own default model.
        *self.applied_model.lock().unwrap() = None;
        self.handoff_context_sent.store(true, Ordering::Release);
        let _ = self
            .tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::CloseSession {
                session_id: previous_session_id,
            })
            .await;
    }

    /// Lists sessions the ACP agent already has on disk, optionally filtered to
    /// a working directory. Errors when the agent does not advertise
    /// `sessionCapabilities.list`.
    pub async fn list_sessions(&self, cwd: Option<PathBuf>) -> Result<Vec<SessionInfo>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::ListSessions { cwd, response_tx })
            .await
            .context("ACP client is unavailable")?;
        response_rx.await.context("ACP request cancelled")?
    }

    /// Abandon the current backend session and start a fresh one. The exhausted
    /// transcript lives on the agent side where goose cannot trim it, so the only
    /// way forward is a new session rebuilt from goose's history via the handoff
    /// memo — which the cleared `handoff_context_sent` re-arms.
    async fn reset_backend_session(&self) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::NewSession { response_tx })
            .await
            .context("ACP client is unavailable")?;
        let response = response_rx
            .await
            .context("ACP session creation cancelled")??;
        let previous_session_id = {
            let mut session = self.session.lock().unwrap();
            let previous = session.id.clone();
            *session = AcpSession {
                id: response.session_id.clone(),
                response,
            };
            previous
        };
        self.handoff_context_sent.store(false, Ordering::Release);
        let _ = self
            .tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::CloseSession {
                session_id: previous_session_id,
            })
            .await;
        Ok(())
    }

    pub(crate) async fn send_set_mode(&self, _goose_id: &str, mode_id: String) -> Result<()> {
        let session_id = self.session_id();
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::SetMode {
                session_id,
                mode_id,
                response_tx,
            })
            .await
            .context("ACP client is unavailable")?;
        await_child_response(response_rx, "session/set_mode", CHILD_REQUEST_TIMEOUT).await?
    }

    pub(crate) async fn send_set_config_option(
        &self,
        _goose_id: &str,
        config_id: String,
        value: String,
    ) -> Result<()> {
        match self
            .request_set_config_option(config_id, value, None)
            .await?
        {
            SetConfigOptionOutcome::Applied => Ok(()),
            SetConfigOptionOutcome::Rejected(error) => Err(error),
        }
    }

    /// `cancel_epoch` ties the request to a reply's cancel scope, so the
    /// client loop can skip or stop awaiting it once that reply is cancelled.
    /// `None` for out-of-band updates, which always run.
    async fn request_set_config_option(
        &self,
        config_id: String,
        value: String,
        cancel_epoch: Option<u64>,
    ) -> Result<SetConfigOptionOutcome> {
        let session_id = self.acp_session_id();
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::SetConfigOption {
                session_id,
                config_id,
                value,
                cancel_epoch,
                response_tx,
            })
            .await
            .context("ACP client is unavailable")?;
        match await_child_response(
            response_rx,
            "session/set_config_option",
            CHILD_REQUEST_TIMEOUT,
        )
        .await?
        {
            Ok(()) => Ok(SetConfigOptionOutcome::Applied),
            Err(error) => Ok(SetConfigOptionOutcome::Rejected(error)),
        }
    }

    /// Re-apply the model selection config option when the active session model
    /// differs from what was last applied. ACP agents that select their model
    /// via a config option (e.g. Copilot) need this so resumed or switched
    /// sessions actually use the requested model instead of the agent default.
    /// Returns the effective model for usage attribution, or `None` when a
    /// rejected initial selection leaves the active model unknown.
    async fn apply_model_if_changed(&self, model_name: &str) -> Result<Option<String>> {
        let Some(config_id) = self.model_config_option_id.clone() else {
            return Ok(Some(model_name.to_string()));
        };
        // A setup abandoned by an earlier cancel is still on the wire, and the
        // ACP server applies config options in spawned tasks, so it could land
        // after this selection and leave the backend on the abandoned model
        // while this reply prompts. Let it settle first — it invalidates the
        // memo below as it does — so the selection this prompt runs under is
        // applied last. The wait is on the calling reply, not the serial
        // client loop, and ends early if that reply is itself cancelled.
        //
        // This precedes the sentinel return below: a prompt that keeps the
        // backend's current model is just as exposed to an abandoned setup
        // landing mid-turn, and has no selection of its own to overwrite it.
        let scope = self.cancel_epoch.load(Ordering::SeqCst);
        tokio::select! {
            biased;
            () = await_cancelled_scope(&self.cancel_notify, &self.cancelled_scopes, scope) => {
                return Err(anyhow::anyhow!(REPLY_CANCELLED));
            }
            () = self.model_setups_in_flight.await_settled() => {}
        }

        if model_name == ACP_CURRENT_MODEL {
            return Ok(Some(model_name.to_string()));
        }

        let applied_model = self
            .applied_model
            .lock()
            .map_err(|_| anyhow::anyhow!("applied_model lock poisoned"))?
            .clone();
        if applied_model.as_deref() == Some(model_name) {
            return Ok(Some(model_name.to_string()));
        }

        // The request reaches the backend before it is known to have settled,
        // so no value is trustworthy until it answers: clear the memo first
        // and only record the new model once it does. An attempt abandoned by
        // a cancel therefore leaves the next reply re-applying its model.
        {
            let mut applied = self
                .applied_model
                .lock()
                .map_err(|_| anyhow::anyhow!("applied_model lock poisoned"))?;
            *applied = None;
        }

        // Applied in this reply's cancel scope: a cancel that lands while the
        // backend is still handling it frees the client loop instead of
        // stalling the next prompt behind it.
        match self
            .request_set_config_option(config_id, model_name.to_string(), Some(scope))
            .await?
        {
            SetConfigOptionOutcome::Applied => {}
            SetConfigOptionOutcome::Rejected(error) => {
                // A cancel-abandoned attempt is a failed reply, not a model
                // the agent declined: propagate it, leaving the memo cleared
                // so the next reply re-applies its model.
                if error.to_string().contains(REPLY_CANCELLED) {
                    return Err(error);
                }
                tracing::warn!(
                    model = model_name,
                    error = %error,
                    "ACP agent rejected model config option; continuing with current model"
                );
                // A rejection means the backend kept its model, so the memo
                // cleared above can be restored — otherwise every later reply
                // would re-send (and re-warn about) the same rejected option.
                let mut applied = self
                    .applied_model
                    .lock()
                    .map_err(|_| anyhow::anyhow!("applied_model lock poisoned"))?;
                *applied = applied_model.clone();
                return Ok(applied_model);
            }
        }

        let mut applied = self
            .applied_model
            .lock()
            .map_err(|_| anyhow::anyhow!("applied_model lock poisoned"))?;
        *applied = Some(model_name.to_string());
        Ok(Some(model_name.to_string()))
    }

    fn effort_capability(&self) -> Result<Option<ThinkingEffortCapability>> {
        Ok(self
            .effort
            .capability
            .lock()
            .map_err(|_| anyhow::anyhow!("effort_state lock poisoned"))?
            .clone())
    }

    /// The redundant-send guard is the mirrored capability's `current`, not a
    /// goose-side record of the last sent value: the agent's `SetConfigOption`
    /// response refreshes `effort_state` before this call returns, and later
    /// refreshes track the agent resetting its own effort.
    async fn set_effort_option(
        &self,
        goose_id: &str,
        option_id: &str,
        value: String,
    ) -> Result<()> {
        {
            let state = self
                .effort
                .capability
                .lock()
                .map_err(|_| anyhow::anyhow!("effort_state lock poisoned"))?;
            let current = state
                .as_ref()
                .and_then(|capability| capability.current.as_deref());
            if current == Some(value.as_str()) {
                return Ok(());
            }
        }

        self.send_set_config_option(goose_id, option_id.to_string(), value)
            .await
    }

    /// Forward the session's thinking effort to the agent when it differs from
    /// the agent's mirrored current value. A recreated provider (model switch,
    /// provider switch, session reload) starts from the agent's own default, so
    /// the value has to be re-applied rather than assumed. It comes from
    /// `resolve_effort_value`, the same resolver the config menu advertises
    /// from, so the selection ACP clients see is the one that gets sent.
    async fn apply_effort_if_changed(&self, model_config: &ModelConfig) -> Result<()> {
        let Some(capability) = self.effort_capability()? else {
            return Ok(());
        };
        let Some(mapped) = resolve_effort_value(&capability, model_config) else {
            return Ok(());
        };

        self.set_effort_option("", &capability.option_id, mapped)
            .await
    }

    async fn prompt(
        &self,
        session_id: SessionId,
        content: Vec<ContentBlock>,
        claimed_handoff: bool,
    ) -> Result<mpsc::Receiver<AcpUpdate>> {
        let (response_tx, response_rx) = mpsc::channel(64);
        self.tx
            .as_ref()
            .unwrap()
            .send(ClientRequest::Prompt {
                session_id,
                content,
                cancel_epoch: self.cancel_epoch.load(Ordering::SeqCst),
                claimed_handoff,
                response_tx,
            })
            .await
            .context("ACP client is unavailable")?;
        Ok(response_rx)
    }

    fn session_has_config_option(&self, category: SessionConfigOptionCategory) -> bool {
        self.session()
            .response
            .config_options
            .as_ref()
            .is_some_and(|opts| opts.iter().any(|o| o.category.as_ref() == Some(&category)))
    }

    fn claim_handoff_context(&self, messages: &[Message]) -> HandoffContextClaim {
        let first_prompt = !self.handoff_context_sent.swap(true, Ordering::AcqRel);
        HandoffContextClaim {
            first_prompt,
            include_context: first_prompt && has_handoff_context(messages),
        }
    }

    /// Prior conversation, bounded against the agent's context window. The agent's own
    /// system prompt and tool schemas are invisible to us, hence the conservative share.
    async fn bounded_handoff_memo(
        &self,
        model_config: &ModelConfig,
        messages: &[Message],
        current_prompt: &[ContentBlock],
    ) -> Option<String> {
        let last_user_index = last_user_message_index(messages)?;
        let counter = match create_token_counter().await {
            Ok(counter) => counter,
            Err(error) => {
                tracing::error!(%error, "no token counter, dropping ACP handoff context");
                return None;
            }
        };

        let context_limit = crate::context_limit::get_context_limit(self, &model_config.model_name)
            .await
            .ok()?;
        let budget = memo_token_budget(context_limit, prompt_token_cost(current_prompt, &counter));

        build_handoff_context_memo(&messages[..last_user_index], budget, &counter)
    }
}

struct TextRun {
    id: String,
    created: i64,
    provider_message_id: Option<String>,
}

/// The id and timestamp for the next chunk of `run`, starting a new run when the
/// agent has moved on to another message. A subagent's tool calls do not end a
/// run, so when the agent replies twice with only subagent work in between, its
/// own message id is the only sign that the second reply is not more of the first.
fn continue_text_run(
    run: &mut Option<TextRun>,
    provider_message_id: Option<&str>,
) -> (String, i64) {
    let same_message = |run: &TextRun| match (&run.provider_message_id, provider_message_id) {
        (Some(current), Some(incoming)) => current == incoming,
        _ => true,
    };
    if !run.as_ref().is_some_and(same_message) {
        *run = None;
    }
    let run = run.get_or_insert_with(|| TextRun {
        id: uuid::Uuid::new_v4().to_string(),
        created: chrono::Utc::now().timestamp(),
        provider_message_id: None,
    });
    if run.provider_message_id.is_none() {
        run.provider_message_id = provider_message_id.map(str::to_string);
    }
    (run.id.clone(), run.created)
}

#[async_trait::async_trait]
impl Provider for AcpProvider {
    fn activity(&self) -> Option<oi_kit_providers::base::ProviderActivity> {
        Some(self.activity.snapshot())
    }

    fn take_compaction(&self) -> bool {
        self.activity.take_compaction()
    }

    fn get_name(&self) -> &str {
        &self.name
    }

    fn provider_session_id(&self) -> Option<String> {
        Some(self.acp_session_id().to_string())
    }

    fn skip_canonical_filtering(&self) -> bool {
        // ACP agents advertise their own model ids, which are CLI/account-specific
        // and often absent from the canonical registry, and the agent's order is
        // its priority order. Keep the live list intact for inventory/config.
        true
    }

    async fn resume(&self, session_id: &str) -> Result<(), ProviderError> {
        if self.acp_session_id().0.as_ref() == session_id {
            return Ok(());
        }

        let loaded = self
            .load_session(SessionId::new(session_id))
            .await
            .map_err(|error| ProviderError::RequestFailed(error.to_string()))?;
        self.switch_to_existing_history(loaded).await;
        Ok(())
    }

    async fn truncate_context(&self, kept: &[Message]) -> Result<(), ProviderError> {
        if let Some((source_session_id, message_id)) = fork_point(kept, &self.name) {
            match self.fork_session(source_session_id, message_id).await {
                Ok(forked) => {
                    self.switch_to_existing_history(forked).await;
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Could not fork the ACP session at the edited prompt; starting a fresh one"
                    );
                }
            }
        }
        // A fresh session gets the kept history from goose as a handoff memo
        // with the next prompt.
        self.reset_context().await
    }

    async fn get_context_limit(&self, model: &str, override_limit: Option<usize>) -> usize {
        oi_kit_providers::context_limit::ContextLimitResolver::new(self.get_name())
            .resolve(model, override_limit, || async {
                let size = self.context_size.load(Ordering::Relaxed);
                Ok((size > 0).then_some(size as usize))
            })
            .await
    }

    async fn update_mode(&self, session_id: &str, mode: GooseMode) -> Result<(), ProviderError> {
        if let Some(candidates) = self.mode_mapping.get(&mode) {
            let mode_str = select_mode_id(candidates, self.session().response.modes.as_ref())
                .ok_or_else(|| {
                    ProviderError::RequestFailed(format!(
                        "None of the mode ids [{}] are offered by the agent",
                        candidates.join(", ")
                    ))
                })?;
            if self.session_has_config_option(SessionConfigOptionCategory::Mode) {
                self.send_set_config_option(session_id, "mode".into(), mode_str)
                    .await
                    .map_err(|e| {
                        ProviderError::RequestFailed(format!("Failed to set mode: {e}"))
                    })?;
            } else {
                self.send_set_mode(session_id, mode_str)
                    .await
                    .map_err(|e| {
                        ProviderError::RequestFailed(format!("Failed to set mode: {e}"))
                    })?;
            }
        }

        if let Ok(mut guard) = self.goose_mode.lock() {
            *guard = mode;
        }
        Ok(())
    }

    fn thinking_effort_support(&self) -> ThinkingEffortSupport {
        match self.effort_capability().ok().flatten() {
            Some(capability) => ThinkingEffortSupport::Options(capability),
            None => ThinkingEffortSupport::Unsupported,
        }
    }

    fn subscribe_thinking_effort_support(&self) -> Option<watch::Receiver<ThinkingEffortSupport>> {
        Some(self.effort.updates.subscribe())
    }

    fn llm_backend_state(&self) -> Option<LlmBackendState> {
        self.supports_llm_backends.then(|| LlmBackendState {
            active: self.llm_backend(),
            in_use: self.llm_backend_in_use(),
        })
    }

    async fn set_llm_backend(&self, backend: Option<LlmBackend>) -> Result<(), ProviderError> {
        self.switch_llm_backend(backend)
            .await
            .map_err(|error| ProviderError::ExecutionError(error.to_string()))
    }

    async fn set_thinking_effort(
        &self,
        session_id: &str,
        value: &str,
    ) -> Result<bool, ProviderError> {
        let capability = self
            .effort_capability()
            .map_err(|e| ProviderError::RequestFailed(e.to_string()))?;
        // No effort selector: the only advertised choice is `off`, which is a
        // no-op. Falling back to the caller's legacy path would respawn the
        // agent, while accepting any other value would persist a setting that
        // was never applied.
        let Some(capability) = capability else {
            return if value.eq_ignore_ascii_case("off") {
                Ok(true)
            } else {
                Err(ProviderError::InvalidValue(format!(
                    "Agent offers no thinking effort '{value}'"
                )))
            };
        };
        let mapped = map_effort_value(&capability, value).ok_or_else(|| {
            ProviderError::InvalidValue(format!("Agent offers no thinking effort '{value}'"))
        })?;

        self.set_effort_option(session_id, &capability.option_id, mapped)
            .await
            .map_err(|e| effort_option_error(value, e))?;
        Ok(true)
    }

    async fn apply_model_selection(&self, model_config: &ModelConfig) -> Result<(), ProviderError> {
        self.apply_model_if_changed(&model_config.model_name)
            .await
            .map(|_| ())
            .map_err(|e| {
                ProviderError::RequestFailed(format!("Failed to set ACP model option: {e}"))
            })
    }

    fn permission_routing(&self) -> PermissionRouting {
        PermissionRouting::ActionRequired
    }

    fn manages_own_context(&self) -> bool {
        true
    }

    fn live_context_tokens(&self) -> Option<u64> {
        match self.context_used.load(Ordering::Relaxed) {
            0 => None,
            used => Some(used),
        }
    }

    fn set_out_of_band_message_callback(&self, callback: Arc<dyn Fn(Message) + Send + Sync>) {
        self.out_of_band_publisher.set_callback(callback);
    }

    async fn cancel(&self, _session_id: &str, scope: u64) {
        // Record first: if the prompt has not reached the wire yet, the
        // notification below targets no active run and the backend ignores
        // it, so the client loop must observe this around the prompt send to
        // suppress or re-cancel the turn. Recording the caller's scope — not
        // the current epoch — keeps a forwarder that fires late, after a newer
        // reply bumped the epoch, from suppressing that newer reply's prompts.
        if let Ok(mut scopes) = self.cancelled_scopes.lock() {
            scopes.insert(scope);
        }
        self.cancel_notify.notify_waiters();
        // Only notify the backend when the prompt currently in flight belongs
        // to the scope being cancelled: `session/cancel` is session-scoped, so
        // sending it for any other scope would abort a run the caller did not
        // cancel — a stale forwarder from a finished reply hitting a newer
        // reply's prompt, or a newer reply cancelled while its own prompt is
        // still queued behind an older one. With nothing in flight the
        // notification targets no active run anyway. In every one of those
        // cases the latch above is what suppresses (or re-cancels) that
        // scope's prompt in the client loop.
        if self.active_prompt_epoch.load(Ordering::SeqCst) != scope {
            return;
        }
        let Some(cx) = self.agent_cx.get() else {
            return;
        };
        if let Err(e) = cx.send_notification(CancelNotification::new(self.acp_session_id())) {
            tracing::warn!(error = %e, "failed to send ACP session/cancel");
        }
    }

    async fn steer(&self, _session_id: &str, message: &Message) -> bool {
        if !self.supports_steering {
            return false;
        }
        // Like `cancel()`, this goes straight to the connection: the client
        // loop is blocked on the very prompt being steered.
        let epoch = self.active_prompt_epoch.load(Ordering::SeqCst);
        if epoch == 0 || scope_cancelled(&self.cancelled_scopes, epoch) {
            return false;
        }
        let Some(cx) = self.agent_cx.get() else {
            return false;
        };
        let prompt = messages_to_prompt(std::slice::from_ref(message), None);
        if prompt.is_empty() {
            return false;
        }
        // Read before the request: once the agent injects the steer, that
        // prompt cannot settle until the steer is answered, so this is still
        // the sender of the turn the steer joined.
        let Some(stream_tx) = self.prompt_response_tx.lock().unwrap().clone() else {
            return false;
        };
        let request = cx
            .send_request(SteeringRequest::new(self.acp_session_id(), prompt))
            .block_task();
        match tokio::time::timeout(CHILD_REQUEST_TIMEOUT, request).await {
            Ok(Ok(response)) if response.injected() => {}
            Ok(Ok(_)) => return false,
            Ok(Err(error)) => {
                tracing::warn!(%error, "ACP agent rejected a steer; queueing it instead");
                return false;
            }
            // Unknown whether the agent took it. Queueing risks the agent seeing
            // it twice, which beats it never arriving.
            Err(_) => {
                tracing::warn!("ACP agent did not answer a steer; queueing it instead");
                return false;
            }
        }
        if stream_tx
            .send(AcpUpdate::Steered(message.clone().with_steer()))
            .await
            .is_err()
        {
            tracing::warn!("ACP turn ended before goose could record the steer it took");
        }
        true
    }

    fn begin_cancel_scope(&self) -> u64 {
        // Bump the epoch instead of clearing the latch: prompts from a
        // cancelled reply may still sit in the client-loop queue and must
        // stay cancelled, while the new reply's prompts capture the fresh
        // epoch and are unaffected.
        self.cancel_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    async fn handle_permission_confirmation(
        &self,
        request_id: &str,
        confirmation: &PermissionConfirmation,
    ) -> bool {
        let mut pending = self.pending_confirmations.lock().await;
        if let Some(tx) = pending.remove(request_id) {
            let _ = tx.send(confirmation.clone());
            return true;
        }
        false
    }

    async fn stream(
        &self,
        model_config: &ModelConfig,
        _system: &str,
        messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        if self.session_exhausted.swap(false, Ordering::AcqRel) {
            self.reset_backend_session().await.map_err(|e| {
                ProviderError::RequestFailed(format!(
                    "Failed to replace exhausted ACP session: {e}"
                ))
            })?;
        }
        let session_id = self.session_id();
        let activity = self.activity.clone();
        let failed_before_prompt = |error: ProviderError| {
            activity.turn_failed_before_prompt(error.to_string(), now_ms());
            error
        };

        let model_name = self
            .apply_model_if_changed(&model_config.model_name)
            .await
            .map_err(|e| {
                ProviderError::RequestFailed(format!("Failed to set ACP model option: {e}"))
            })
            .map_err(failed_before_prompt)?
            .unwrap_or_else(|| "unknown".to_string());

        self.apply_effort_if_changed(model_config)
            .await
            .map_err(|e| {
                ProviderError::RequestFailed(format!("Failed to set ACP effort option: {e}"))
            })
            .map_err(failed_before_prompt)?;

        let current_prompt_blocks = messages_to_prompt(messages, None);
        if current_prompt_blocks.is_empty() {
            return Ok(Box::pin(futures::stream::empty()));
        }

        let claim = self.claim_handoff_context(messages);
        let mut handoff_claim_guard =
            HandoffContextClaimGuard::new(self.handoff_context_sent.clone(), claim.first_prompt);
        let memo = if claim.include_context {
            self.bounded_handoff_memo(model_config, messages, &current_prompt_blocks)
                .await
        } else {
            None
        };
        if claim.include_context && memo.is_none() {
            // Nothing fit beside this turn's prompt, so the context never left goose. Give
            // it back rather than marking a handoff that never happened as done — a single
            // oversized turn would otherwise cost the session its whole history.
            handoff_claim_guard.rollback();
        }
        // A memo is only ever an estimate of what the agent will accept, so keep the bare
        // prompt to retry with. Without it a bad estimate leaves the session unresumable.
        let (prompt_blocks, mut bare_retry_blocks) = match memo {
            Some(memo) => (
                messages_to_prompt(messages, Some(memo)),
                Some(current_prompt_blocks),
            ),
            None => (current_prompt_blocks, None),
        };
        // Drop any tool-call buffer state left over from a prior prompt
        // (e.g. cancelled or interrupted before its terminal status arrived).
        if let Ok(mut buffer) = self.pending_tool_updates.lock() {
            buffer.clear();
        }
        self.out_of_band_publisher.end_run();
        let mut rx = match self
            .prompt(session_id.clone(), prompt_blocks, claim.first_prompt)
            .await
        {
            Ok(rx) => rx,
            Err(e) => match bare_retry_blocks.take() {
                Some(blocks) => {
                    // Consume the handoff before retrying. The memo is the only thing this
                    // attempt added, so rebuilding it next time would reproduce the same
                    // rejection and leave the session permanently unresumable.
                    handoff_claim_guard.commit();
                    // The claim was just committed, so the bare retry carries
                    // no handoff claim of its own to roll back on suppression.
                    self.prompt(session_id.clone(), blocks, false)
                        .await
                        .map_err(|retry_error| {
                            ProviderError::RequestFailed(format!(
                                "Failed to send ACP prompt: {retry_error}"
                            ))
                        })?
                }
                // Nothing was added to this prompt, so the guard rolls the claim back as
                // it drops and the next attempt can still carry the context.
                None => {
                    return Err(ProviderError::RequestFailed(format!(
                        "Failed to send ACP prompt: {e}"
                    )));
                }
            },
        };
        // The mid-stream bare retry below re-sends within this same reply, so
        // it stays in this reply's cancel scope.
        let prompt_cancel_epoch = self.cancel_epoch.load(Ordering::SeqCst);
        let bare_retry =
            bare_retry_blocks.map(|blocks| (self.tx.as_ref().unwrap().clone(), session_id, blocks));

        let pending_confirmations = self.pending_confirmations.clone();
        let session_exhausted = self.session_exhausted.clone();
        let goose_mode = *self
            .goose_mode
            .lock()
            .map_err(|_| ProviderError::RequestFailed("goose_mode lock poisoned".into()))?;

        let context_used = self.context_used.clone();
        Ok(Box::pin(try_stream! {
            let mut bare_retry = bare_retry;
            let mut updates_seen = 0usize;
            let mut rejected_tool_calls: HashSet<String> = HashSet::new();
            // Stable id+timestamp per contiguous run so Desktop coalesces chunks into one bubble.
            let mut text_run: Option<TextRun> = None;
            let mut thought_run: Option<TextRun> = None;
            let mut yielded_content = false;

            while let Some(update) = rx.recv().await {
                updates_seen += 1;
                match update {
                    AcpUpdate::Text(text, message_id) => {
                        let (id, ts) = continue_text_run(&mut text_run, message_id.as_deref());
                        let message = acp_text_update_message(text, id, ts)
                            .with_provider_message_id(message_id);
                        yielded_content = true;
                        yield (Some(message), None);
                    }
                    AcpUpdate::Thought(text, message_id) => {
                        let (id, ts) = continue_text_run(&mut thought_run, message_id.as_deref());
                        let message = acp_thought_update_message(text, id, ts, message_id);
                        yielded_content = true;
                        yield (Some(message), None);
                    }
                    AcpUpdate::ToolCallStart { id, name, kind, raw_input, parent_tool_call_id } => {
                        // A subagent's call runs beside the main reply rather than
                        // interrupting it, so the reply keeps its message and the
                        // chunks after the call join the bubble before it.
                        if parent_tool_call_id.is_none() {
                            text_run = None;
                            thought_run = None;
                        }
                        yielded_content = true;
                        yield (
                            Some(acp_tool_request_message(
                                id,
                                name,
                                kind,
                                raw_input,
                                parent_tool_call_id,
                            )),
                            None,
                        );
                    }
                    AcpUpdate::ToolCallComplete {
                        id,
                        raw_output,
                        content,
                        is_error,
                        parent_tool_call_id,
                        compaction,
                    } => {
                        if parent_tool_call_id.is_none() {
                            text_run = None;
                            thought_run = None;
                        }
                        yielded_content = true;
                        if rejected_tool_calls.remove(&id) {
                            let denial = vec![RmcpContent::text("Tool call was denied.")];
                            let result = CallToolResult::error(denial);
                            let message = Message::user().with_tool_response(id, Ok(result));
                            yield (Some(message), None);
                        } else {
                            let message =
                                acp_tool_response_message(
                                    id,
                                    raw_output,
                                    content,
                                    is_error,
                                    compaction,
                                );
                            yield (Some(message), None);
                        }
                    }
                    AcpUpdate::Steered(message) => {
                        text_run = None;
                        thought_run = None;
                        yield (Some(message), None);
                    }
                    AcpUpdate::PermissionRequest { request, response_tx } => {
                        text_run = None;
                        thought_run = None;
                        if let Some(decision) = permission_decision_from_mode(goose_mode) {
                            if decision.should_record_rejection() {
                                rejected_tool_calls.insert(request.tool_call.tool_call_id.0.to_string());
                            }
                            let _ = response_tx.send(map_permission_response(&request, decision));
                            continue;
                        }

                        let request_id = request.tool_call.tool_call_id.0.to_string();
                        let (tx, rx) = oneshot::channel();

                        pending_confirmations
                            .lock()
                            .await
                            .insert(request_id.clone(), tx);

                        activity.permission_requested(now_ms());
                        if let Some(action_required) = build_action_required_message(&request) {
                            yield (Some(action_required), None);
                        }

                        let confirmation = rx.await.unwrap_or(PermissionConfirmation {
                            principal_type: PrincipalType::Tool,
                            permission: Permission::Cancel,
                        });

                        pending_confirmations.lock().await.remove(&request_id);
                        activity.permission_resolved(now_ms());

                        let decision = PermissionDecision::from(confirmation.permission);
                        if decision.should_record_rejection() {
                            rejected_tool_calls.insert(request.tool_call.tool_call_id.0.to_string());
                        }
                        let _ = response_tx.send(map_permission_response(&request, decision));
                    }
                    AcpUpdate::Complete(reason, usage) => {
                        if !yielded_content {
                            // An empty-looking turn usually means the final
                            // text chunks are still in flight: they arrive on
                            // the dispatch loop while the request loop forwards
                            // Complete, so they can land behind it. Give them a
                            // bounded window before ending the turn — an empty
                            // turn makes the agent loop re-run the whole prompt.
                            let deadline = tokio::time::Instant::now() + LATE_CHUNK_GRACE;
                            loop {
                                match tokio::time::timeout_at(deadline, rx.recv()).await {
                                    Ok(Some(AcpUpdate::Text(text, message_id))) => {
                                        let (id, ts) = continue_text_run(&mut text_run, message_id.as_deref());
                                        let message = acp_text_update_message(text, id, ts)
                                            .with_provider_message_id(message_id);
                                        yield (Some(message), None);
                                    }
                                    Ok(Some(AcpUpdate::Thought(text, message_id))) => {
                                        let (id, ts) = continue_text_run(&mut thought_run, message_id.as_deref());
                                        let message =
                                            acp_thought_update_message(text, id, ts, message_id);
                                        yield (Some(message), None);
                                    }
                                    Ok(Some(AcpUpdate::Error(e))) => {
                                        Err(provider_error_from_acp(e))?;
                                    }
                                    _ => break,
                                }
                            }
                        }
                        // Prefer retrying context over silently losing it. A harness may have
                        // ingested the memo before cancelling or refusing, so a retry can duplicate
                        // it, but treating an unprocessed handoff as delivered is unrecoverable.
                        if matches!(reason, StopReason::Cancelled | StopReason::Refusal) {
                            handoff_claim_guard.rollback();
                        } else {
                            handoff_claim_guard.commit();
                        }
                        if let Some(usage) = usage {
                            let provider_usage = ProviderUsage::new(
                                model_name.clone(),
                                Usage::new(
                                    Some(usage.input_tokens as i64),
                                    Some(usage.output_tokens as i64),
                                    Some(context_tokens(&context_used, usage.total_tokens)),
                                ),
                            );
                            yield (None, Some(provider_usage));
                        }
                        break;
                    }
                    AcpUpdate::Error(e) => {
                        let retry_could_help = retry_without_memo_could_help(&e);
                        let context_exhausted = is_context_exhausted_error(&e);
                        let error = provider_error_from_acp(e);
                        if updates_seen == 1 && retry_could_help {
                            if let Some((tx, session_id, blocks)) = bare_retry.take() {
                                // Consume the handoff before retrying. The agent has already
                                // seen and rejected this memo, so rebuilding it on a later
                                // turn would reproduce the rejection forever.
                                handoff_claim_guard.commit();
                                let (response_tx, response_rx) = mpsc::channel(64);
                                let request = ClientRequest::Prompt {
                                    session_id,
                                    content: blocks,
                                    cancel_epoch: prompt_cancel_epoch,
                                    claimed_handoff: false,
                                    response_tx,
                                };
                                if tx.send(request).await.is_ok() {
                                    tracing::error!(
                                        %error,
                                        "ACP prompt with handoff context rejected, retrying without it"
                                    );
                                    rx = response_rx;
                                    updates_seen = 0;
                                    continue;
                                }
                            }
                        }
                        // Reset before yielding so an immediate retry can include the handoff even
                        // while the failed stream value is still alive.
                        handoff_claim_guard.rollback();
                        if context_exhausted {
                            // No memo left to drop: the agent's own transcript no longer
                            // fits its context window, and goose cannot trim it there.
                            // Mark the session for replacement so the next prompt starts
                            // fresh and rebuilds context via the handoff memo.
                            session_exhausted.store(true, Ordering::Release);
                            Err(ProviderError::ContextLengthExceeded(error.to_string()))?;
                        }
                        Err(error)?;
                    }
                }
            }
        }))
    }

    async fn fetch_supported_models(&self) -> Result<Vec<String>, ProviderError> {
        let (_, available) = resolve_model_info(&self.name, &self.session().response)?;
        Ok(available)
    }

    async fn reset_context(&self) -> Result<(), ProviderError> {
        let tx = self.tx.as_ref().ok_or_else(|| {
            ProviderError::ExecutionError("ACP client is unavailable".to_string())
        })?;

        let session = open_session(tx).await.map_err(|e| {
            ProviderError::ExecutionError(format!(
                "ACP {} failed: {e}",
                AGENT_METHOD_NAMES.session_new
            ))
        })?;

        let previous = std::mem::replace(
            &mut *self.session.lock().expect("ACP session lock poisoned"),
            session,
        );
        close_session(tx, previous.id).await;
        self.handoff_context_sent.store(false, Ordering::Release);
        self.context_size.store(0, Ordering::Relaxed);
        self.context_used.store(0, Ordering::Relaxed);
        *self
            .applied_model
            .lock()
            .expect("applied_model lock poisoned") = None;

        Ok(())
    }
}

/// Ask the client loop for a fresh agent-side session.
async fn open_session(tx: &mpsc::Sender<ClientRequest>) -> Result<AcpSession> {
    let (response_tx, response_rx) = oneshot::channel();
    tx.send(ClientRequest::NewSession { response_tx })
        .await
        .context("ACP client is unavailable")?;
    let response = response_rx
        .await
        .context("ACP session creation cancelled")??;

    Ok(AcpSession {
        id: response.session_id.clone(),
        response,
    })
}

/// Updates arriving before any session exists cannot be attributed, so they are
/// accepted; once a session is known, only that session's updates are.
fn is_active_session(active: &Arc<Mutex<Option<SessionId>>>, incoming: &SessionId) -> bool {
    match active.lock() {
        Ok(guard) => guard.as_ref().is_none_or(|active| active == incoming),
        Err(_) => true,
    }
}

/// Points the update filter at a session that finished setup. Both `session/new`
/// and `session/load` land here: whichever ran last is the session goose prompts
/// against, and only its updates may be delivered. A session that failed setup
/// is never returned to the caller, so it never becomes that session.
fn latch_active_session(
    active: &Arc<Mutex<Option<SessionId>>>,
    result: &Result<NewSessionResponse>,
) {
    if let Ok(session) = result {
        if let Ok(mut guard) = active.lock() {
            *guard = Some(session.session_id.clone());
        }
    }
}

/// Best-effort release of a session goose no longer prompts against. Failures
/// only leak an idle agent-side session, which shutdown cleans up anyway.
async fn close_session(tx: &mpsc::Sender<ClientRequest>, session_id: SessionId) {
    if let Err(e) = tx.send(ClientRequest::CloseSession { session_id }).await {
        tracing::debug!(method = AGENT_METHOD_NAMES.session_close, error = %e, "failed to queue close");
    }
}

impl Drop for AcpProvider {
    fn drop(&mut self) {
        self.tx.take();
        let _cancel_tx = self.cancel_tx.take();
        if let Some(h) = self.loop_thread.take() {
            // The loop gives the agent up to AGENT_SHUTDOWN_GRACE to exit; don't
            // stall a runtime worker for that long.
            let join = || h.join();
            let joined = match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(join)
                }
                _ => join(),
            };
            if let Err(e) = joined {
                tracing::debug!("AcpClientLoop thread panicked: {e:?}");
            }
        }
    }
}

struct AcpClientLoop {
    config: AcpProviderConfig,
    goose_mode: Arc<Mutex<GooseMode>>,
    prompt_response_tx: PromptResponseSender,
    pending_tool_updates: Arc<Mutex<HashMap<String, AccumulatedToolCall>>>,
    context_size: Arc<AtomicU64>,
    context_used: Arc<AtomicU64>,
    out_of_band_publisher: OutOfBandMessagePublisher,
    effort: AcpEffortState,
    /// What the agent's own updates say about its progress; see [`AcpActivity`].
    activity: AcpActivity,
    /// Session the notification handler will accept updates for. `reset_context`
    /// leaves a superseded session that may still emit trailing usage and mode
    /// updates; without this those would overwrite the fresh session's state.
    active_session: Arc<Mutex<Option<SessionId>>>,
    agent_cx: Arc<OnceLock<ConnectionTo<Agent>>>,
    cancelled_scopes: Arc<Mutex<HashSet<u64>>>,
    active_prompt_epoch: Arc<AtomicU64>,
    cancel_notify: Arc<tokio::sync::Notify>,
    handoff_context_sent: Arc<AtomicBool>,
    applied_model: Arc<Mutex<Option<String>>>,
    model_setups_in_flight: Arc<ModelSetupsInFlight>,
}

impl AcpClientLoop {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: AcpProviderConfig,
        goose_mode: Arc<Mutex<GooseMode>>,
        prompt_response_tx: PromptResponseSender,
        pending_tool_updates: Arc<Mutex<HashMap<String, AccumulatedToolCall>>>,
        context_size: Arc<AtomicU64>,
        context_used: Arc<AtomicU64>,
        out_of_band_publisher: OutOfBandMessagePublisher,
        effort: AcpEffortState,
        activity: AcpActivity,
        agent_cx: Arc<OnceLock<ConnectionTo<Agent>>>,
        cancelled_scopes: Arc<Mutex<HashSet<u64>>>,
        active_prompt_epoch: Arc<AtomicU64>,
        handoff_context_sent: Arc<AtomicBool>,
        cancel_notify: Arc<tokio::sync::Notify>,
        applied_model: Arc<Mutex<Option<String>>>,
        model_setups_in_flight: Arc<ModelSetupsInFlight>,
    ) -> Self {
        Self {
            config,
            goose_mode,
            prompt_response_tx,
            pending_tool_updates,
            context_size,
            context_used,
            out_of_band_publisher,
            effort,
            activity,
            active_session: Arc::new(Mutex::new(None)),
            agent_cx,
            cancelled_scopes,
            active_prompt_epoch,
            handoff_context_sent,
            cancel_notify,
            applied_model,
            model_setups_in_flight,
        }
    }

    async fn spawn(
        self,
        mut rx: mpsc::Receiver<ClientRequest>,
        init_tx: oneshot::Sender<Result<InitializeResponse>>,
    ) {
        let child = match spawn_acp_process(&self.config).await {
            Ok(c) => c,
            Err(e) => {
                let _ = init_tx.send(Err(anyhow::anyhow!("{e}")));
                tracing::error!("failed to spawn ACP process: {e}");
                self.activity.mark_exited();
                return;
            }
        };

        match self.run_with_child(child, &mut rx, init_tx).await {
            Ok(()) => tracing::debug!("ACP protocol loop exited cleanly"),
            Err(e) => tracing::error!(error = %e, "ACP protocol loop error"),
        }
    }

    async fn run_with_child(
        self,
        mut child: Child,
        rx: &mut mpsc::Receiver<ClientRequest>,
        init_tx: oneshot::Sender<Result<InitializeResponse>>,
    ) -> Result<()> {
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(forward_child_stderr(stderr));
        }
        let transport =
            agent_client_protocol::ByteStreams::new(stdin.compat_write(), stdout.compat());
        let activity = self.activity.clone();
        let result = self.run(transport, rx, init_tx).await;
        // The connection ends when the agent process does, whichever went first.
        activity.mark_exited();
        stop_agent_process(&mut child, AGENT_SHUTDOWN_GRACE).await;
        result
    }

    async fn run(
        self,
        transport: impl agent_client_protocol::ConnectTo<Client> + 'static,
        rx: &mut mpsc::Receiver<ClientRequest>,
        init_tx: oneshot::Sender<Result<InitializeResponse>>,
    ) -> Result<()> {
        let AcpClientLoop {
            config,
            goose_mode,
            prompt_response_tx,
            pending_tool_updates,
            context_size,
            context_used,
            out_of_band_publisher,
            effort,
            activity,
            active_session,
            agent_cx,
            cancelled_scopes,
            active_prompt_epoch,
            cancel_notify,
            handoff_context_sent,
            applied_model,
            model_setups_in_flight,
        } = self;
        let notification_callback = config.notification_callback.clone();
        let reverse_modes = reverse_mode_mapping(&config.mode_mapping);
        let session_state = AcpSessionState::new(effort, activity.clone());

        Client
            .builder()
            .on_receive_notification(
                {
                    let prompt_response_tx = prompt_response_tx.clone();
                    let reverse_modes = reverse_modes.clone();
                    let goose_mode = goose_mode.clone();
                    let pending_tool_updates = pending_tool_updates.clone();
                    let context_size = context_size.clone();
                    let context_used = context_used.clone();
                    let out_of_band_publisher = out_of_band_publisher.clone();
                    let session_state = session_state.clone();
                    let active_session = active_session.clone();
                    async move |notification: SessionNotification, _cx| {
                        let is_current =
                            session_state.active_id.lock().is_ok_and(|active| {
                                active
                                    .as_ref()
                                    .is_none_or(|id| id == &notification.session_id)
                            }) && is_active_session(&active_session, &notification.session_id);
                        if !is_current {
                            tracing::debug!(
                                session_id = %notification.session_id,
                                "ignoring update for superseded ACP session"
                            );
                            return Ok(());
                        }
                        session_state
                            .activity
                            .record_update(&notification.update, now_ms());
                        if let Some(ref cb) = notification_callback {
                            cb(notification.clone());
                        }
                        match &notification.update {
                            SessionUpdate::CurrentModeUpdate(update) => {
                                if let Some(mode) = resolve_mode(
                                    &reverse_modes,
                                    update.current_mode_id.0.as_ref(),
                                    &goose_mode,
                                ) {
                                    if let Ok(mut guard) = goose_mode.lock() {
                                        *guard = mode;
                                    }
                                }
                            }
                            SessionUpdate::ConfigOptionUpdate(update) => {
                                publish_effort_state(&session_state.effort, &update.config_options);
                                for opt in &update.config_options {
                                    if opt.category == Some(SessionConfigOptionCategory::Mode) {
                                        if let SessionConfigKind::Select(sel) = &opt.kind {
                                            if let Some(mode) = resolve_mode(
                                                &reverse_modes,
                                                sel.current_value.0.as_ref(),
                                                &goose_mode,
                                            ) {
                                                if let Ok(mut guard) = goose_mode.lock() {
                                                    *guard = mode;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            SessionUpdate::UsageUpdate(usage) => {
                                context_size.store(usage.size, Ordering::Relaxed);
                                context_used.store(usage.used, Ordering::Relaxed);
                            }
                            _ => {}
                        }
                        // Clone the sender out of the lock: deliver_or_publish
                        // awaits, so a full channel back-pressures the dispatch
                        // loop rather than silently dropping the update, and a
                        // guard held across that await could deadlock against
                        // the request loop. Tool-call accumulation runs whether
                        // or not a turn is live, so a call that starts in one
                        // turn and finishes out of band still pairs up.
                        let tx = prompt_response_tx.lock().ok().and_then(|g| g.clone());
                        let update = match notification.update {
                            SessionUpdate::AgentMessageChunk(ContentChunk {
                                content: ContentBlock::Text(text),
                                message_id,
                                ..
                            }) => {
                                deliver_or_publish(
                                    tx.as_ref(),
                                    &out_of_band_publisher,
                                    AcpUpdate::Text(text, message_id.map(|id| id.to_string())),
                                )
                                .await;
                                return Ok(());
                            }
                            SessionUpdate::AgentThoughtChunk(ContentChunk {
                                content: ContentBlock::Text(TextContent { text, .. }),
                                message_id,
                                ..
                            }) => {
                                deliver_or_publish(
                                    tx.as_ref(),
                                    &out_of_band_publisher,
                                    AcpUpdate::Thought(text, message_id.map(|id| id.to_string())),
                                )
                                .await;
                                return Ok(());
                            }
                            update => update,
                        };
                        match update {
                            SessionUpdate::ToolCall(tool_call) => {
                                let id = tool_call.tool_call_id.0.to_string();
                                let initial_status = tool_call.status;
                                let synchronous_terminal = matches!(
                                    initial_status,
                                    ToolCallStatus::Completed | ToolCallStatus::Failed
                                );
                                // ACP carries no canonical tool name to clients — only
                                // `title` (display) and `kind` (category). We pass `title`
                                // for renderer affordance, surface `kind` separately via
                                // tool_meta for stable categorization, and the
                                // goose.external_dispatch marker keeps `name` off the
                                // agent loop's routing/auth paths.
                                let parent_tool_call_id =
                                    subagent_parent_tool_call_id(tool_call.meta.as_ref());
                                let mut start = Some(PendingToolCallStart {
                                    name: tool_call.title.clone(),
                                    kind: tool_call.kind,
                                    raw_input: tool_call.raw_input.clone(),
                                    parent_tool_call_id: parent_tool_call_id.clone(),
                                });
                                // A call announced mid-stream waits for the refinement
                                // that describes it. A terminal one has no refinement
                                // coming, so it goes out as-is.
                                let announce_now =
                                    start.as_ref().is_some_and(|start| start.is_described())
                                        || synchronous_terminal;
                                // Seed the buffer; drain immediately if the call is
                                // already terminal (synchronous tool, no follow-up).
                                let synchronous_accumulated =
                                    if let Ok(mut buffer) = pending_tool_updates.lock() {
                                        let entry = buffer.entry(id.clone()).or_default();
                                        if let Some(raw_output) = tool_call.raw_output.clone() {
                                            entry.raw_output = Some(raw_output);
                                        }
                                        entry.content.extend(tool_call.content.clone());
                                        entry.parent_tool_call_id = parent_tool_call_id.clone();
                                        entry.compaction |= tool_call.title == COMPACTION_TITLE;
                                        if !announce_now {
                                            entry.pending_start = start.take();
                                        }
                                        if synchronous_terminal {
                                            buffer.remove(&id)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };
                                if let Some(start) = start {
                                    deliver_or_publish(
                                        tx.as_ref(),
                                        &out_of_band_publisher,
                                        start.into_update(id.clone()),
                                    )
                                    .await;
                                }
                                if let Some(accumulated) = synchronous_accumulated {
                                    let content = if accumulated.content.is_empty() {
                                        None
                                    } else {
                                        Some(accumulated.content)
                                    };
                                    deliver_or_publish(
                                        tx.as_ref(),
                                        &out_of_band_publisher,
                                        AcpUpdate::ToolCallComplete {
                                            id,
                                            raw_output: accumulated.raw_output,
                                            content,
                                            is_error: matches!(
                                                initial_status,
                                                ToolCallStatus::Failed
                                            ),
                                            parent_tool_call_id: accumulated.parent_tool_call_id,
                                            compaction: accumulated.compaction,
                                        },
                                    )
                                    .await;
                                }
                            }
                            SessionUpdate::ToolCallUpdate(update) => {
                                let id = update.tool_call_id.0.to_string();
                                // A background command exits long after its call
                                // was drained, so this must not start a new entry.
                                if update.fields.status.is_none()
                                    && update
                                        .meta
                                        .as_ref()
                                        .is_some_and(|meta| meta.contains_key("terminal_exit"))
                                {
                                    return Ok(());
                                }
                                // Merge patch-like fields; only emit the result on
                                // terminal status, but release a held announcement as
                                // soon as this update describes the call.
                                let terminal_status = update.fields.status.filter(|s| {
                                    matches!(s, ToolCallStatus::Completed | ToolCallStatus::Failed)
                                });
                                let carries_output = update.fields.raw_output.is_some()
                                    || update.fields.content.is_some();
                                let mut released_start = None;
                                let accumulated = if let Ok(mut buffer) =
                                    pending_tool_updates.lock()
                                {
                                    let entry = buffer.entry(id.clone()).or_default();
                                    if let Some(raw_output) = update.fields.raw_output.clone() {
                                        entry.raw_output = Some(raw_output);
                                    }
                                    if let Some(content) = update.fields.content.clone() {
                                        entry.content.extend(content);
                                    }
                                    if let Some(output) = terminal_output_data(update.meta.as_ref())
                                    {
                                        entry.terminal_output.push_str(output);
                                    }
                                    if entry.parent_tool_call_id.is_none() {
                                        entry.parent_tool_call_id =
                                            subagent_parent_tool_call_id(update.meta.as_ref());
                                    }
                                    entry.compaction |=
                                        update.fields.title.as_deref() == Some(COMPACTION_TITLE);
                                    if let Some(start) = entry.pending_start.as_mut() {
                                        start.refine(&update.fields);
                                        // Release once the call is described, and
                                        // unconditionally once it produces output or
                                        // ends — a response must never reach the turn
                                        // without its request, and work in flight is
                                        // worth showing even undescribed.
                                        if start.is_described()
                                            || carries_output
                                            || terminal_status.is_some()
                                        {
                                            released_start = entry.pending_start.take();
                                        }
                                    }
                                    if terminal_status.is_some() {
                                        buffer.remove(&id)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                if let Some(start) = released_start {
                                    deliver_or_publish(
                                        tx.as_ref(),
                                        &out_of_band_publisher,
                                        start.into_update(id.clone()),
                                    )
                                    .await;
                                }
                                if let (Some(accumulated), Some(status)) =
                                    (accumulated, terminal_status)
                                {
                                    let compaction = accumulated.compaction;
                                    let (raw_output, content, parent_tool_call_id) =
                                        accumulated.into_result_parts();
                                    deliver_or_publish(
                                        tx.as_ref(),
                                        &out_of_band_publisher,
                                        AcpUpdate::ToolCallComplete {
                                            id,
                                            raw_output,
                                            content,
                                            is_error: matches!(status, ToolCallStatus::Failed),
                                            parent_tool_call_id,
                                            compaction,
                                        },
                                    )
                                    .await;
                                }
                            }
                            _ => {}
                        }
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                {
                    let prompt_response_tx = prompt_response_tx.clone();
                    async move |request: RequestPermissionRequest, responder, _connection_cx| {
                        let (response_tx, response_rx) = oneshot::channel();

                        let handler = prompt_response_tx
                            .lock()
                            .ok()
                            .as_ref()
                            .and_then(|g| g.as_ref().cloned());
                        let tx =
                            handler.ok_or_else(agent_client_protocol::Error::internal_error)?;

                        if tx.is_closed() {
                            return Err(agent_client_protocol::Error::internal_error());
                        }

                        tx.try_send(AcpUpdate::PermissionRequest {
                            request: Box::new(request),
                            response_tx,
                        })
                        .map_err(|_| agent_client_protocol::Error::internal_error())?;

                        let response = response_rx.await.unwrap_or_else(|_| {
                            RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
                        });
                        responder.respond(response)
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                let _ = agent_cx.set(cx.clone());
                handle_requests(
                    config,
                    goose_mode,
                    cx,
                    rx,
                    prompt_response_tx,
                    session_state,
                    active_session,
                    cancelled_scopes,
                    active_prompt_epoch,
                    cancel_notify,
                    handoff_context_sent,
                    applied_model,
                    model_setups_in_flight,
                    init_tx,
                )
                .await
            })
            .await?;

        Ok(())
    }
}

/// Forwards an ACP child's stderr to tracing line by line.
///
/// Lines longer than `MAX_LINE_LEN` are flushed in chunks so a child that
/// emits unbounded output without newlines (e.g. carriage-return progress
/// bars or binary data) cannot cause unbounded memory growth.
async fn forward_child_stderr(mut stderr: tokio::process::ChildStderr) {
    const MAX_LINE_LEN: usize = 8192;
    const READ_CHUNK: usize = 1024;

    let mut line: Vec<u8> = Vec::with_capacity(256);
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' {
                        emit_stderr_line(&mut line);
                    } else {
                        line.push(b);
                        if line.len() >= MAX_LINE_LEN {
                            emit_stderr_line(&mut line);
                        }
                    }
                }
            }
            Err(e) => {
                tracing::debug!(target: "goose::acp::child::stderr", error = %e, "stderr read error");
                break;
            }
        }
    }
    emit_stderr_line(&mut line);
}

fn emit_stderr_line(line: &mut Vec<u8>) {
    if line.is_empty() {
        return;
    }
    let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
    tracing::info!(target: "goose::acp::child::stderr", "{}", String::from_utf8_lossy(trimmed));
    line.clear();
}

/// How long an agent gets to wind down once goose lets go of it. claude-agent-acp
/// waits up to 5 s for the turns it cancels before it closes Claude Code.
const AGENT_SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

/// Asks the agent to exit, gives it and everything it started time to finish,
/// then kills whatever is left.
///
/// A SIGKILL on the agent alone orphans its own children: claude-agent-acp never
/// gets to close its Claude Code process, which keeps running under launchd with
/// no window, waking for its background tasks and acting on them. SIGTERM (or
/// stdin EOF) instead makes the adapter tear its sessions down: it cancels their
/// turns, stops their background work, and closes Claude Code, leaving the
/// transcript intact for a later session/load.
#[cfg(unix)]
async fn stop_agent_process(child: &mut Child, grace: Duration) {
    // configure_subprocess makes the agent a process-group leader, so its pid
    // names the group that holds it and the processes it started.
    let Some(pid) = child.id() else {
        return;
    };
    let group = pid as libc::pid_t;
    let deadline = tokio::time::Instant::now() + grace;
    // SAFETY: kill only sends a signal; the pid is our own unreaped child.
    unsafe { libc::kill(group, libc::SIGTERM) };
    if tokio::time::timeout_at(deadline, child.wait())
        .await
        .is_ok()
    {
        // The agent is gone, but the processes it stopped may still be saving state.
        while process_group_alive(group) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    if process_group_alive(group) {
        tracing::warn!(
            pid,
            grace_secs = grace.as_secs(),
            "ACP agent did not exit in time; killing its process group"
        );
        // SAFETY: as above, for the agent's own process group.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(unix)]
fn process_group_alive(group: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the group exists and may be signaled.
    unsafe { libc::killpg(group, 0) == 0 }
}

#[cfg(not(unix))]
async fn stop_agent_process(child: &mut Child, _grace: Duration) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn spawn_acp_process(config: &AcpProviderConfig) -> Result<Child> {
    let mut cmd = Command::new(&config.command);
    cmd.args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(command_dir) = config.command.parent() {
        // npm adapters commonly use `/usr/bin/env node`, while desktop PATH may omit their bin dir.
        let path = std::env::join_paths(
            std::iter::once(command_dir.to_path_buf()).chain(
                std::env::var_os("PATH")
                    .as_ref()
                    .map(std::env::split_paths)
                    .into_iter()
                    .flatten(),
            ),
        )?;
        cmd.env("PATH", path);
    }

    for key in &config.env_remove {
        cmd.env_remove(key);
    }

    for (key, value) in &config.env {
        cmd.env(key, value);
    }

    configure_subprocess(&mut cmd);
    cmd.spawn().context("failed to spawn ACP process")
}

/// Model setups the client loop has taken off its queue. ACP has no way to
/// retract a request, so one a cancel abandons stays on the wire and the
/// backend may apply it at any point; until every setup has settled, no later
/// selection can be known to be the one the backend ends up on.
///
/// A setup is counted from the moment the loop picks it up rather than from
/// the moment the loop notices its reply was cancelled. The reply is released
/// by observing the cancel itself, on a task of its own, so it can race ahead
/// of the loop: counting at cancel time would leave the next selection seeing
/// nothing in flight while an abandoned request was already on the wire.
/// Anything not yet counted has not reached the backend either — the loop
/// drops a request whose scope is already cancelled before sending it.
#[derive(Default)]
struct ModelSetupsInFlight {
    count: AtomicU64,
    settled: tokio::sync::Notify,
}

impl ModelSetupsInFlight {
    fn enter(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
    }

    fn leave(&self) {
        if self.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.settled.notify_waiters();
        }
    }

    /// Resolves once no setup is in flight. Registering with `Notify` before
    /// re-reading the count keeps a settlement that lands between the two from
    /// being missed.
    async fn await_settled(&self) {
        loop {
            let settled = self.settled.notified();
            if self.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            settled.await;
        }
    }
}

/// Whether `cancel()` has fired for this exact scope.
fn scope_cancelled(cancelled_scopes: &Mutex<HashSet<u64>>, scope: u64) -> bool {
    cancelled_scopes
        .lock()
        .is_ok_and(|scopes| scopes.contains(&scope))
}

/// Resolves once a cancel has been recorded for `scope`. Registering with
/// `Notify` before re-reading the set keeps a cancel that lands between the
/// two from being missed.
async fn await_cancelled_scope(
    cancel_notify: &tokio::sync::Notify,
    cancelled_scopes: &Mutex<HashSet<u64>>,
    scope: u64,
) {
    loop {
        let notified = cancel_notify.notified();
        if scope_cancelled(cancelled_scopes, scope) {
            return;
        }
        notified.await;
    }
}

fn log_undelivered<E: std::fmt::Debug>(result: Result<(), E>, method: &str) {
    if let Err(e) = result {
        tracing::debug!(method, error = ?e, "response not delivered");
    }
}

fn acp_method_error(method: &str, error: agent_client_protocol::Error) -> anyhow::Error {
    let message = format!("ACP {method} failed: {error}");
    anyhow::Error::new(error).context(message)
}

#[allow(clippy::too_many_arguments)]
async fn handle_requests(
    config: AcpProviderConfig,
    goose_mode: Arc<Mutex<GooseMode>>,
    cx: ConnectionTo<Agent>,
    rx: &mut mpsc::Receiver<ClientRequest>,
    prompt_response_tx: PromptResponseSender,
    session_state: AcpSessionState,
    active_session: Arc<Mutex<Option<SessionId>>>,
    cancelled_scopes: Arc<Mutex<HashSet<u64>>>,
    active_prompt_epoch: Arc<AtomicU64>,
    cancel_notify: Arc<tokio::sync::Notify>,
    handoff_context_sent: Arc<AtomicBool>,
    applied_model: Arc<Mutex<Option<String>>>,
    model_setups_in_flight: Arc<ModelSetupsInFlight>,
    init_tx: oneshot::Sender<Result<InitializeResponse>>,
) -> Result<(), agent_client_protocol::Error> {
    let mut init_tx = Some(init_tx);

    let mut client_capabilities = ClientCapabilities::new();
    if config.negotiate_terminal_output {
        let mut meta = agent_client_protocol::schema::v1::Meta::new();
        meta.insert("terminal_output".to_string(), serde_json::Value::Bool(true));
        client_capabilities = client_capabilities.meta(meta);
    }
    let initialized = tokio::time::timeout(
        STARTUP_TIMEOUT,
        cx.send_request(
            InitializeRequest::new(ProtocolVersion::V1).client_capabilities(client_capabilities),
        )
        .block_task(),
    )
    .await;
    let init_response: InitializeResponse = match initialized {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(err)) => Err(format!(
            "ACP {} failed: {err}",
            AGENT_METHOD_NAMES.initialize
        )),
        Err(_) => Err(format!(
            "ACP {} timed out after {}s",
            AGENT_METHOD_NAMES.initialize,
            STARTUP_TIMEOUT.as_secs()
        )),
    }
    .map_err(|message| {
        if let Some(tx) = init_tx.take() {
            let _ = tx.send(Err(anyhow::anyhow!(message.clone())));
        }
        agent_client_protocol::Error::internal_error().data(message)
    })?;

    let supports_close = init_response
        .agent_capabilities
        .session_capabilities
        .close
        .is_some();
    let supports_load = init_response.agent_capabilities.load_session;
    let supports_fork = init_response
        .agent_capabilities
        .session_capabilities
        .fork
        .is_some();
    let supports_list_sessions = init_response
        .agent_capabilities
        .session_capabilities
        .list
        .is_some();
    let supports_llm_backends = init_response.agent_capabilities.providers.is_some();
    let mcp_capabilities = init_response.agent_capabilities.mcp_capabilities.clone();

    // Routing has to be in place before the first session is created: the agent
    // bakes it into each session's query, so a session created first would keep
    // talking to the wrong backend until it is recreated.
    if let Some(backend) = config.llm_backend.clone() {
        if let Err(error) = apply_llm_backend(&cx, supports_llm_backends, Some(backend)).await {
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Err(error));
            }
            return Ok(());
        }
    }

    if let Some(tx) = init_tx.take() {
        log_undelivered(tx.send(Ok(init_response)), AGENT_METHOD_NAMES.initialize);
    }

    let mut session_ids: Vec<SessionId> = Vec::new();

    while let Some(request) = rx.recv().await {
        match request {
            ClientRequest::NewSession { response_tx } => {
                let mcp_servers = filter_supported_servers(&config.mcp_servers, &mcp_capabilities);
                // One deadline over the whole startup exchange: `session/new` plus the
                // config-option and mode requests that follow it. Any of them can wedge, and
                // `AcpProvider::start` is blocked on the session oneshot while this thread owns
                // the child, so an unbounded await anywhere here pins the adapter process.
                let started = tokio::time::timeout(STARTUP_TIMEOUT, async {
                    let session = cx
                        .send_request(
                            NewSessionRequest::new(config.work_dir.clone())
                                .mcp_servers(mcp_servers),
                        )
                        .block_task()
                        .await
                        .map_err(|err| acp_method_error(AGENT_METHOD_NAMES.session_new, err))?;
                    *session_state.active_id.lock().unwrap() = Some(session.session_id.clone());
                    session_ids.push(session.session_id.clone());
                    if let Some(config_options) = session.config_options.as_deref() {
                        publish_effort_state(&session_state.effort, config_options);
                    }
                    apply_session_config_options(
                        &config,
                        &cx,
                        session.session_id.clone(),
                        &session_state.effort,
                    )
                    .await?;
                    apply_session_mode(&config, &goose_mode, &cx, session).await
                })
                .await;
                let result = started.unwrap_or_else(|_| {
                    Err(anyhow::anyhow!(
                        "ACP {} startup timed out after {}s",
                        AGENT_METHOD_NAMES.session_new,
                        STARTUP_TIMEOUT.as_secs()
                    ))
                });
                latch_active_session(&active_session, &result);
                log_undelivered(response_tx.send(result), AGENT_METHOD_NAMES.session_new);
            }
            ClientRequest::LoadSession {
                session_id,
                response_tx,
            } => {
                let previous_session_id = session_state
                    .active_id
                    .lock()
                    .unwrap()
                    .replace(session_id.clone());
                let previous_effort_state = replace_effort_state(&session_state.effort, None);
                let result = if supports_load {
                    let mcp_servers =
                        filter_supported_servers(&config.mcp_servers, &mcp_capabilities);
                    cx.send_request(
                        LoadSessionRequest::new(session_id.clone(), config.work_dir.clone())
                            .mcp_servers(mcp_servers),
                    )
                    .block_task()
                    .await
                    .map(|response| {
                        NewSessionResponse::new(session_id.clone())
                            .modes(response.modes)
                            .config_options(response.config_options)
                            .meta(response.meta)
                    })
                    .map_err(anyhow::Error::from)
                } else {
                    Err(anyhow::anyhow!("ACP agent does not support session/load"))
                };
                let result = match result {
                    Ok(session) => {
                        session_ids.push(session.session_id.clone());
                        if let Some(config_options) = session.config_options.as_deref() {
                            publish_effort_state(&session_state.effort, config_options);
                        }
                        apply_session_config_options(
                            &config,
                            &cx,
                            session.session_id.clone(),
                            &session_state.effort,
                        )
                        .await?;
                        apply_session_mode(&config, &goose_mode, &cx, session).await
                    }
                    Err(error) => {
                        *session_state.active_id.lock().unwrap() = previous_session_id;
                        replace_effort_state(&session_state.effort, previous_effort_state);
                        Err(error)
                    }
                };
                // Without this latch a resume leaves the filter on the session
                // it replaced, and every chunk of every later turn is dropped
                // as superseded: turns arrive empty though the backend answered.
                latch_active_session(&active_session, &result);
                log_undelivered(response_tx.send(result), AGENT_METHOD_NAMES.session_load);
            }
            ClientRequest::ForkSession {
                session_id,
                message_id,
                response_tx,
            } => {
                let result = if supports_fork {
                    let mcp_servers =
                        filter_supported_servers(&config.mcp_servers, &mcp_capabilities);
                    let forked = cx
                        .send_request(
                            ForkSessionRequest::new(session_id, config.work_dir.clone())
                                .mcp_servers(mcp_servers)
                                .meta(fork_point_meta(&message_id)),
                        )
                        .block_task()
                        .await
                        .map_err(|err| acp_method_error(AGENT_METHOD_NAMES.session_fork, err));
                    match forked {
                        Ok(response) => {
                            let session = NewSessionResponse::new(response.session_id)
                                .modes(response.modes)
                                .config_options(response.config_options)
                                .meta(response.meta);
                            *session_state.active_id.lock().unwrap() =
                                Some(session.session_id.clone());
                            session_ids.push(session.session_id.clone());
                            if let Some(config_options) = session.config_options.as_deref() {
                                publish_effort_state(&session_state.effort, config_options);
                            }
                            apply_session_config_options(
                                &config,
                                &cx,
                                session.session_id.clone(),
                                &session_state.effort,
                            )
                            .await?;
                            apply_session_mode(&config, &goose_mode, &cx, session).await
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    Err(anyhow::anyhow!("ACP agent does not support session/fork"))
                };
                latch_active_session(&active_session, &result);
                log_undelivered(response_tx.send(result), AGENT_METHOD_NAMES.session_fork);
            }
            ClientRequest::CloseSession { session_id } => {
                if supports_close {
                    if let Err(error) = cx
                        .send_request(CloseSessionRequest::new(session_id.clone()))
                        .block_task()
                        .await
                    {
                        tracing::debug!(method = AGENT_METHOD_NAMES.session_close, session_id = %session_id, %error, "failed to close replaced ACP session");
                    }
                }
                session_ids.retain(|id| id != &session_id);
            }
            ClientRequest::ListSessions { cwd, response_tx } => {
                let result = if supports_list_sessions {
                    cx.send_request(ListSessionsRequest::new().cwd(cwd))
                        .block_task()
                        .await
                        .map(|response| response.sessions)
                        .map_err(|err| {
                            anyhow::anyhow!("ACP {} failed: {err}", AGENT_METHOD_NAMES.session_list)
                        })
                } else {
                    Err(anyhow::anyhow!(
                        "ACP agent does not support {}",
                        AGENT_METHOD_NAMES.session_list
                    ))
                };
                log_undelivered(response_tx.send(result), AGENT_METHOD_NAMES.session_list);
            }
            ClientRequest::SetMode {
                session_id,
                mode_id,
                response_tx,
            } => {
                let result: Result<()> = cx
                    .send_request(SetSessionModeRequest::new(session_id, mode_id))
                    .block_task()
                    .await
                    .map(|_| ())
                    .map_err(anyhow::Error::from);
                log_undelivered(
                    response_tx.send(result),
                    AGENT_METHOD_NAMES.session_set_mode,
                );
            }
            ClientRequest::SetConfigOption {
                session_id,
                config_id,
                value,
                cancel_epoch,
                response_tx,
            } => {
                // Counted before the scope check so that every request this
                // arm can put on the wire is already in flight by the time it
                // is sent, even if its reply is released by a cancel first.
                model_setups_in_flight.enter();
                let cancelled = |epoch| scope_cancelled(&cancelled_scopes, epoch);
                if cancel_epoch.is_some_and(cancelled) {
                    model_setups_in_flight.leave();
                    log_undelivered(
                        response_tx.send(Err(anyhow::anyhow!(REPLY_CANCELLED))),
                        AGENT_METHOD_NAMES.session_set_config_option,
                    );
                    continue;
                }

                let value_id = agent_client_protocol::schema::v1::SessionConfigValueId::new(value);
                let req = SetSessionConfigOptionRequest::new(session_id, config_id, value_id);
                let mut request = Box::pin(cx.send_request(req).block_task());
                // Stop awaiting a cancelled reply's setup request so the next
                // prompt is not queued behind a backend that may never answer.
                // The request itself stays on the wire — ACP has no way to
                // retract it — but the serial loop is free again.
                let settled = match cancel_epoch {
                    Some(epoch) => tokio::select! {
                        biased;
                        () = await_cancelled_scope(&cancel_notify, &cancelled_scopes, epoch) => None,
                        response = &mut request => Some(response),
                    },
                    None => Some(request.as_mut().await),
                };
                // The agent rebuilds per-model effort levels in this response,
                // so it is the freshest source after a goose-initiated switch.
                let result: Result<()> = match settled {
                    Some(response) => {
                        model_setups_in_flight.leave();
                        response
                            .map(|response| {
                                publish_effort_state(
                                    &session_state.effort,
                                    &response.config_options,
                                )
                            })
                            .map_err(anyhow::Error::from)
                    }
                    None => {
                        // An abandoned option can still reach the backend after
                        // a later one has been applied, so keep watching it off
                        // the serial loop: the next selection waits for it to
                        // settle, and its settlement marks the applied model
                        // unknown so that selection is re-sent afterwards.
                        let applied_model = applied_model.clone();
                        let model_setups_in_flight = model_setups_in_flight.clone();
                        tokio::spawn(async move {
                            let _ = request.await;
                            if let Ok(mut applied) = applied_model.lock() {
                                *applied = None;
                            }
                            model_setups_in_flight.leave();
                        });
                        Err(anyhow::anyhow!(REPLY_CANCELLED))
                    }
                };
                log_undelivered(
                    response_tx.send(result),
                    AGENT_METHOD_NAMES.session_set_config_option,
                );
            }
            ClientRequest::Prompt {
                session_id,
                content,
                cancel_epoch,
                claimed_handoff,
                response_tx,
            } => {
                // The turn's cancel already fired; a prompt sent now would be
                // its backend's only run and nothing would ever cancel it.
                if scope_cancelled(&cancelled_scopes, cancel_epoch) {
                    // The backend never received this prompt, so give the
                    // one-shot handoff-context claim back to the next prompt.
                    if claimed_handoff {
                        handoff_context_sent.store(false, Ordering::Release);
                    }
                    log_undelivered(
                        response_tx.try_send(AcpUpdate::Complete(StopReason::Cancelled, None)),
                        AGENT_METHOD_NAMES.session_prompt,
                    );
                    continue;
                }

                *prompt_response_tx.lock().unwrap() = Some(response_tx.clone());

                // Mark this epoch's prompt as the active run before it can
                // reach the wire, so `cancel()` for this scope notifies the
                // backend while a stale scope's cancel does not.
                active_prompt_epoch.store(cancel_epoch, Ordering::SeqCst);
                session_state.activity.turn_started(now_ms());
                let request = cx.send_request(PromptRequest::new(session_id.clone(), content));
                // send_request queues the message before returning, so a
                // cancel observed here raced the enqueue and its notification
                // may sit ahead of the prompt on the wire, where the backend
                // ignores it. Re-send it so one lands after the prompt.
                if scope_cancelled(&cancelled_scopes, cancel_epoch) {
                    if let Err(e) = cx.send_notification(CancelNotification::new(session_id)) {
                        tracing::warn!(error = %e, "failed to re-send ACP session/cancel");
                    }
                }
                let response: Result<PromptResponse, _> = request.block_task().await;
                active_prompt_epoch.store(0, Ordering::SeqCst);
                session_state
                    .activity
                    .turn_finished(response.as_ref().err().map(ToString::to_string), now_ms());

                match response {
                    Ok(r) => {
                        log_undelivered(
                            response_tx.try_send(AcpUpdate::Complete(r.stop_reason, r.usage)),
                            AGENT_METHOD_NAMES.session_prompt,
                        );
                    }
                    Err(e) => {
                        log_undelivered(
                            response_tx.try_send(AcpUpdate::Error(e)),
                            AGENT_METHOD_NAMES.session_prompt,
                        );
                    }
                }

                // Deliberately keep prompt_response_tx registered:
                // deliver_or_publish treats a failed send as the signal that
                // no turn is live, so chunks arriving between turns are
                // published out of band instead of vanishing. The next prompt
                // replaces the sender; before the first prompt there is no
                // sender at all and updates are dropped, because a resumed
                // session replays its whole conversation that way.
            }
            ClientRequest::SetLlmBackend {
                backend,
                response_tx,
            } => {
                let result = apply_llm_backend(&cx, supports_llm_backends, backend).await;
                log_undelivered(response_tx.send(result), PROVIDERS_SET_METHOD);
            }
        }
    }

    if supports_close && !supports_load {
        for session_id in session_ids {
            if let Err(e) = cx
                .send_request(CloseSessionRequest::new(session_id.clone()))
                .block_task()
                .await
            {
                tracing::debug!(method = AGENT_METHOD_NAMES.session_close, session_id = %session_id, error = %e, "failed on shutdown");
            }
        }
    }

    Ok(())
}

const PROVIDERS_SET_METHOD: &str = "providers/set";
const PROVIDERS_DISABLE_METHOD: &str = "providers/disable";

/// Point the agent at `backend`, or restore its own routing with `None`.
async fn apply_llm_backend(
    cx: &ConnectionTo<Agent>,
    supported: bool,
    backend: Option<LlmBackend>,
) -> Result<()> {
    if !supported {
        return Err(anyhow::anyhow!(
            "ACP agent does not advertise the providers capability, so its LLM backend cannot be selected"
        ));
    }

    match backend {
        Some(backend) => {
            let label = backend.label();
            cx.send_request(set_provider_request(&backend))
                .block_task()
                .await
                .map_err(|err| {
                    anyhow::anyhow!("ACP agent rejected {PROVIDERS_SET_METHOD} for {label}: {err}")
                })?;
        }
        None => {
            cx.send_request(disable_request())
                .block_task()
                .await
                .map_err(|err| anyhow::anyhow!("ACP {PROVIDERS_DISABLE_METHOD} failed: {err}"))?;
        }
    }
    Ok(())
}

async fn apply_session_config_options(
    config: &AcpProviderConfig,
    cx: &ConnectionTo<Agent>,
    session_id: SessionId,
    effort: &AcpEffortState,
) -> Result<()> {
    for (config_id, value) in &config.session_config_options {
        let value_id = agent_client_protocol::schema::v1::SessionConfigValueId::new(value.clone());
        let response = cx
            .send_request(SetSessionConfigOptionRequest::new(
                session_id.clone(),
                config_id.clone(),
                value_id,
            ))
            .block_task()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "ACP agent rejected {} for '{}': {err}",
                    AGENT_METHOD_NAMES.session_set_config_option,
                    config_id
                )
            })?;
        // Pinning the model here makes the agent rebuild its per-model effort
        // levels, so this response supersedes the session/new snapshot.
        publish_effort_state(effort, &response.config_options);
    }
    Ok(())
}

async fn apply_session_mode(
    config: &AcpProviderConfig,
    goose_mode: &Arc<Mutex<GooseMode>>,
    cx: &ConnectionTo<Agent>,
    session: NewSessionResponse,
) -> Result<NewSessionResponse> {
    let current_mode = goose_mode.lock().ok().map(|mode| *mode);
    let candidates = initial_mode_candidates(config, current_mode);

    match initial_session_mode(&session, &candidates)? {
        InitialSessionMode::ConfigOption(mode_id) => {
            let value_id = agent_client_protocol::schema::v1::SessionConfigValueId::new(mode_id);
            cx.send_request(SetSessionConfigOptionRequest::new(
                session.session_id.clone(),
                "mode",
                value_id,
            ))
            .block_task()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "ACP agent rejected {} for 'mode': {err}",
                    AGENT_METHOD_NAMES.session_set_config_option
                )
            })?;
        }
        InitialSessionMode::Mode(mode_id) => {
            let _: SetSessionModeResponse = cx
                .send_request(SetSessionModeRequest::new(
                    session.session_id.clone(),
                    mode_id,
                ))
                .block_task()
                .await
                .map_err(|err| {
                    anyhow::anyhow!(
                        "ACP agent rejected {}: {err}",
                        AGENT_METHOD_NAMES.session_set_mode
                    )
                })?;
        }
        InitialSessionMode::Unchanged => {}
    }

    Ok(session)
}

#[derive(Debug, PartialEq)]
enum InitialSessionMode {
    ConfigOption(String),
    Mode(String),
    Unchanged,
}

/// Decide how the current goose mode reaches a freshly opened session. Agents
/// that expose mode as a config option (rather than `session.modes`) start
/// every new session in their own default, so the mode must be re-sent or a
/// session opened by `reset_context` quietly reverts while goose still reports
/// the previously selected mode. Running as part of session setup means a
/// refusal fails the whole `session/new`: the caller keeps its old session
/// instead of adopting one whose permission mode is unknown.
fn initial_session_mode(
    session: &NewSessionResponse,
    candidates: &[String],
) -> Result<InitialSessionMode> {
    if candidates.is_empty() {
        return Ok(InitialSessionMode::Unchanged);
    }

    if session_advertises_mode_config_option(session) {
        return Ok(match select_mode_id(candidates, session.modes.as_ref()) {
            Some(mode_id) => InitialSessionMode::ConfigOption(mode_id),
            None => InitialSessionMode::Unchanged,
        });
    }

    let Some(modes) = session.modes.as_ref() else {
        return Ok(InitialSessionMode::Unchanged);
    };
    let Some(mode_id) = select_mode_id(candidates, Some(modes)) else {
        let available: Vec<String> = modes
            .available_modes
            .iter()
            .map(|mode| mode.id.0.to_string())
            .collect();
        return Err(anyhow::anyhow!(
            "Requested mode(s) [{}] not offered by agent. Available modes: {}",
            candidates.join(", "),
            available.join(", ")
        ));
    };
    if modes.current_mode_id.0.as_ref() == mode_id.as_str() {
        return Ok(InitialSessionMode::Unchanged);
    }
    Ok(InitialSessionMode::Mode(mode_id))
}

fn session_advertises_mode_config_option(session: &NewSessionResponse) -> bool {
    session.config_options.as_ref().is_some_and(|opts| {
        opts.iter()
            .any(|o| o.category.as_ref() == Some(&SessionConfigOptionCategory::Mode))
    })
}

fn initial_mode_candidates(
    config: &AcpProviderConfig,
    current_mode: Option<GooseMode>,
) -> Vec<String> {
    current_mode
        .and_then(|mode| config.mode_mapping.get(&mode).cloned())
        .or_else(|| config.session_mode_id.clone().map(|id| vec![id]))
        .unwrap_or_default()
}

fn select_mode_id(candidates: &[String], modes: Option<&SessionModeState>) -> Option<String> {
    match modes {
        Some(state) => candidates
            .iter()
            .find(|candidate| {
                state
                    .available_modes
                    .iter()
                    .any(|mode| mode.id.0.as_ref() == candidate.as_str())
            })
            .cloned(),
        None => candidates.first().cloned(),
    }
}

pub fn extension_configs_to_mcp_servers(configs: &[ExtensionConfig]) -> Vec<McpServer> {
    let mut servers = Vec::new();

    for config in configs {
        match config {
            ExtensionConfig::External(
                oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
                    name,
                    socket: Some(_),
                    ..
                },
            ) => {
                tracing::debug!(
                    name,
                    "skipping socket-backed HTTP extension, unsupported by ACP"
                );
            }
            ExtensionConfig::External(
                oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
                    name,
                    uri,
                    headers,
                    socket: None,
                    ..
                },
            ) => {
                let http_headers = headers
                    .iter()
                    .map(|(key, value)| HttpHeader::new(key, value))
                    .collect();
                servers.push(McpServer::Http(
                    McpServerHttp::new(name, uri).headers(http_headers),
                ));
            }
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
                name,
                cmd,
                args,
                envs,
                ..
            }) => {
                let env_vars = envs
                    .get_env()
                    .into_iter()
                    .map(|(key, value)| EnvVariable::new(key, value))
                    .collect();

                servers.push(McpServer::Stdio(
                    McpServerStdio::new(name, cmd)
                        .args(args.clone())
                        .env(env_vars),
                ));
            }
            _ => {}
        }
    }

    servers
}

fn filter_supported_servers(
    servers: &[McpServer],
    capabilities: &McpCapabilities,
) -> Vec<McpServer> {
    servers
        .iter()
        .filter(|server| match server {
            McpServer::Http(http) => {
                if !capabilities.http {
                    tracing::debug!(
                        name = http.name,
                        "skipping HTTP server, agent lacks capability"
                    );
                    false
                } else {
                    true
                }
            }
            McpServer::Sse(sse) => {
                tracing::debug!(name = sse.name, "skipping SSE server, unsupported");
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

fn messages_to_prompt(messages: &[Message], handoff_memo: Option<String>) -> Vec<ContentBlock> {
    let Some(last_user_index) = last_user_message_index(messages) else {
        return Vec::new();
    };

    let message = messages[last_user_index].agent_visible_content();
    // The agent only runs a slash command sent on its own, and the request
    // merge folds the turn-context event into the prompt message, so drop it.
    let is_slash_command = message
        .content
        .iter()
        .find_map(|content| content.as_text())
        .is_some_and(|text| text.starts_with('/'));
    let mut current_prompt_blocks = Vec::new();
    for content in &message.content {
        match content {
            MessageContent::Text(text) if is_slash_command && is_turn_context_text(&text.text) => {}
            MessageContent::Text(text) => {
                current_prompt_blocks.push(ContentBlock::Text(TextContent::new(text.text.clone())));
            }
            MessageContent::Image(image) => {
                current_prompt_blocks.push(ContentBlock::Image(ImageContent::new(
                    &image.data,
                    &image.mime_type,
                )));
            }
            _ => {}
        }
    }

    let Some(memo) = handoff_memo else {
        return current_prompt_blocks;
    };
    if current_prompt_blocks.is_empty() {
        return current_prompt_blocks;
    }

    let mut content_blocks = vec![ContentBlock::Text(TextContent::new(memo))];
    content_blocks.extend(current_prompt_blocks);
    content_blocks
}

/// The agent session and agent message id of the last reply `kept` holds that
/// this provider produced, which is where its own transcript has to be cut.
fn fork_point(kept: &[Message], provider: &str) -> Option<(SessionId, String)> {
    kept.iter().rev().find_map(|message| {
        let message_id = message.metadata.provider_message_id.clone()?;
        let inference = message.metadata.inference.as_ref()?;
        if inference.provider != provider {
            return None;
        }
        let session_id = inference.provider_session_id.clone()?;
        Some((SessionId::new(session_id), message_id))
    })
}

fn is_turn_context_text(text: &str) -> bool {
    text.starts_with(&format!("<{TURN_CONTEXT_TAG}>"))
}

fn last_user_message_index(messages: &[Message]) -> Option<usize> {
    messages
        .iter()
        .rposition(|m| m.role == Role::User && m.is_agent_visible() && !m.is_turn_context())
}

fn has_handoff_context(messages: &[Message]) -> bool {
    last_user_message_index(messages).is_some_and(|last_user_index| {
        messages[..last_user_index]
            .iter()
            .any(|m| m.is_agent_visible() && !m.is_turn_context())
    })
}

fn acp_audience_to_rmcp(annotations: Option<&AcpAnnotations>) -> Option<Vec<Role>> {
    let audience = annotations?.audience.as_ref()?;
    let audience = audience
        .iter()
        .filter_map(|role| match role {
            AcpRole::Assistant => Some(Role::Assistant),
            AcpRole::User => Some(Role::User),
            _ => None,
        })
        .collect::<Vec<_>>();

    if audience.is_empty() {
        None
    } else {
        Some(audience)
    }
}

fn acp_annotations_to_rmcp(annotations: Option<&AcpAnnotations>) -> rmcp::model::Annotations {
    let mut rmcp_annotations = rmcp::model::Annotations::default().with_priority(0.0);
    if let Some(audience) = acp_audience_to_rmcp(annotations) {
        rmcp_annotations = rmcp_annotations.with_audience(audience);
    }
    rmcp_annotations
}

fn acp_text_content_to_rmcp(text: TextContent) -> RmcpContent {
    RmcpContent::Text(
        rmcp::model::TextContent::new(sanitize_unicode_tags(&text.text))
            .with_annotations(acp_annotations_to_rmcp(text.annotations.as_ref())),
    )
}

fn acp_image_content_to_rmcp(image: ImageContent) -> RmcpContent {
    RmcpContent::Image(
        rmcp::model::ImageContent::new(image.data, image.mime_type)
            .with_annotations(acp_annotations_to_rmcp(image.annotations.as_ref())),
    )
}

fn visible_rmcp_text(text: impl Into<String>) -> RmcpContent {
    visible_rmcp_text_with_annotations(text, None)
}

fn visible_rmcp_text_with_annotations(
    text: impl Into<String>,
    annotations: Option<&AcpAnnotations>,
) -> RmcpContent {
    RmcpContent::Text(
        rmcp::model::TextContent::new(text).with_annotations(acp_annotations_to_rmcp(annotations)),
    )
}

fn acp_content_annotations(content: &ContentBlock) -> Option<&AcpAnnotations> {
    match content {
        ContentBlock::Text(content) => content.annotations.as_ref(),
        ContentBlock::Image(content) => content.annotations.as_ref(),
        ContentBlock::Audio(content) => content.annotations.as_ref(),
        ContentBlock::ResourceLink(content) => content.annotations.as_ref(),
        ContentBlock::Resource(content) => content.annotations.as_ref(),
        _ => None,
    }
}

/// Build the tool-request message for a call the ACP agent is running itself.
///
/// external_dispatch tells the agent loop not to redispatch this call.
/// goose.acp.kind preserves ACP's stable categorization for downstream
/// consumers (metrics, observability, icon selection) independent of the
/// display title we put in `name`.
fn acp_tool_request_message(
    id: String,
    name: String,
    kind: ToolKind,
    raw_input: Option<serde_json::Value>,
    parent_tool_call_id: Option<String>,
) -> Message {
    let mut params = CallToolRequestParams::new(name);
    if let Some(serde_json::Value::Object(map)) = raw_input {
        params = params.with_arguments(map);
    }
    let mut tool_meta = serde_json::json!({
        TOOL_META_EXTERNAL_DISPATCH_KEY: true,
        "goose.acp.kind": kind,
    });
    if let Some(parent) = parent_tool_call_id {
        tool_meta[TOOL_META_ACP_PARENT_TOOL_CALL_KEY] = serde_json::Value::String(parent);
    }
    let compaction = params.name == COMPACTION_TITLE;
    let message =
        Message::assistant().with_tool_request_with_metadata(id, Ok(params), None, Some(tool_meta));
    with_agent_compaction(message, compaction)
}

/// Mark a message that records the agent compacting its own conversation, so
/// session lists do not count it as activity: an idle agent compacts on its
/// own, and that must not wake a snoozed chat.
fn with_agent_compaction(message: Message, compaction: bool) -> Message {
    if compaction {
        let metadata = message.metadata.clone().with_agent_compaction();
        message.with_metadata(metadata)
    } else {
        message
    }
}

/// Build the tool-response message pairing with [`acp_tool_request_message`].
fn acp_tool_response_message(
    id: String,
    raw_output: Option<serde_json::Value>,
    content: Option<Vec<ToolCallContent>>,
    is_error: bool,
    compaction: bool,
) -> Message {
    let result_content = acp_tool_call_content_to_rmcp(content, raw_output);
    let result = if is_error {
        CallToolResult::error(result_content)
    } else {
        CallToolResult::success(result_content)
    };
    with_agent_compaction(
        Message::user().with_tool_response(id, Ok(result)),
        compaction,
    )
}

fn acp_text_update_message(text: TextContent, id: String, created: i64) -> Message {
    Message::new(Role::Assistant, created, vec![])
        .with_content(acp_text_content_to_rmcp(text).into())
        .with_id(id)
}

/// `session/fork` has no standard field for a fork point yet. claude-agent-acp
/// reads the one JetBrains AIR sends in `_meta`, naming an agent message id.
fn fork_point_meta(message_id: &str) -> agent_client_protocol::schema::v1::Meta {
    let mut meta = agent_client_protocol::schema::v1::Meta::new();
    meta.insert(
        "jetbrains".to_string(),
        serde_json::json!({ "air": { "fork": { "version": 1, "messageId": message_id } } }),
    );
    meta
}

fn acp_thought_update_message(
    text: String,
    id: String,
    created: i64,
    message_id: Option<String>,
) -> Message {
    Message::new(Role::Assistant, created, vec![])
        .with_thinking(text, "")
        .with_visibility(true, false)
        .with_id(id)
        .with_provider_message_id(message_id)
}

/// Convert ACP `ToolCallContent` blocks into the rmcp `Content` shape goose's
/// `Message::with_tool_response` consumes. Handles `Content` (text/image/other),
/// `Diff`, and `Terminal` variants; falls back to a JSON serialization of
/// `raw_output` when no blocks are present so the renderer always has something.
fn acp_tool_call_content_to_rmcp(
    content: Option<Vec<ToolCallContent>>,
    raw_output: Option<serde_json::Value>,
) -> Vec<RmcpContent> {
    let mut out = Vec::new();
    if let Some(blocks) = content {
        for block in blocks {
            match block {
                ToolCallContent::Content(val) => match val.content {
                    ContentBlock::Text(text) => {
                        out.push(acp_text_content_to_rmcp(text));
                    }
                    ContentBlock::Image(image) => {
                        out.push(acp_image_content_to_rmcp(image));
                    }
                    other => {
                        if let Ok(json) = serde_json::to_string(&other) {
                            out.push(visible_rmcp_text_with_annotations(
                                json,
                                acp_content_annotations(&other),
                            ));
                        }
                    }
                },
                ToolCallContent::Diff(diff) => {
                    let path = diff.path.display();
                    let body = match diff.old_text.as_deref() {
                        Some(old) => {
                            format!("--- {path}\n{old}\n+++ {path}\n{}", diff.new_text)
                        }
                        None => format!("+++ {path}\n{}", diff.new_text),
                    };
                    out.push(visible_rmcp_text(body));
                }
                ToolCallContent::Terminal(_) => {}
                _ => {}
            }
        }
    }
    if out.is_empty() {
        if let Some(raw) = raw_output {
            let text = match raw {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            };
            out.push(visible_rmcp_text(text));
        }
    }
    out
}

fn build_action_required_message(request: &RequestPermissionRequest) -> Option<Message> {
    let tool_title = request
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "Tool".to_string());

    let arguments = request
        .tool_call
        .fields
        .raw_input
        .as_ref()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let prompt = request
        .tool_call
        .fields
        .content
        .as_ref()
        .and_then(|content| {
            content.iter().find_map(|c| match c {
                ToolCallContent::Content(val) => match &val.content {
                    ContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                },
                _ => None,
            })
        });

    Some(
        Message::assistant()
            .with_action_required(
                request.tool_call.tool_call_id.0.to_string(),
                tool_title,
                arguments,
                prompt,
            )
            .user_only(),
    )
}

fn extract_model_info_from_config_options(
    config_options: &[SessionConfigOption],
) -> Option<(String, Vec<String>)> {
    let select = config_options.iter().find_map(|opt| {
        if opt.category.as_ref() != Some(&SessionConfigOptionCategory::Model) {
            return None;
        }
        match &opt.kind {
            SessionConfigKind::Select(select) => Some(select),
            _ => None,
        }
    })?;

    let current = select.current_value.0.to_string();
    let available = select_option_values(&select.options)
        .into_iter()
        .map(|option| option.value)
        .collect();
    Some((current, available))
}

fn resolve_model_info(
    provider_name: &str,
    response: &NewSessionResponse,
) -> Result<(String, Vec<String>), ProviderError> {
    if let Some(opts) = &response.config_options {
        if let Some((current, available)) = extract_model_info_from_config_options(opts) {
            return Ok((current, available));
        }
    }

    Err(ProviderError::RequestFailed(format!(
        "{provider_name}: agent returned no model config_options"
    )))
}

fn select_option_values(options: &SessionConfigSelectOptions) -> Vec<ThinkingEffortOption> {
    let effort_option = |option: &SessionConfigSelectOption| ThinkingEffortOption {
        value: option.value.0.to_string(),
        label: option.name.clone(),
    };
    match options {
        SessionConfigSelectOptions::Ungrouped(options) => {
            options.iter().map(effort_option).collect()
        }
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter().map(effort_option))
            .collect(),
        _ => Vec::new(),
    }
}

/// Find the agent's thinking-effort selector. Detection is by category so any
/// ACP agent advertising `thought_level` is supported without per-provider
/// config, with the well-known option id as a fallback.
fn extract_effort_capability(
    config_options: &[SessionConfigOption],
) -> Option<ThinkingEffortCapability> {
    let option = config_options
        .iter()
        .find(|opt| opt.category.as_ref() == Some(&SessionConfigOptionCategory::ThoughtLevel))
        .or_else(|| {
            config_options
                .iter()
                .find(|opt| opt.id.0.as_ref() == EFFORT_CONFIG_OPTION_ID)
        })?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };

    let values = select_option_values(&select.options);
    if values.is_empty() {
        return None;
    }
    Some(ThinkingEffortCapability {
        option_id: option.id.0.to_string(),
        values,
        current: Some(select.current_value.0.to_string()),
    })
}

/// Config-options payloads carry the agent's full set, so a payload without an
/// effort selector means the current model has none and the mirrored capability
/// must be dropped.
#[cfg(test)]
fn refresh_effort_state(
    effort_state: &Arc<Mutex<Option<ThinkingEffortCapability>>>,
    config_options: &[SessionConfigOption],
) {
    if let Ok(mut state) = effort_state.lock() {
        *state = extract_effort_capability(config_options);
    }
}

fn publish_effort_support(
    effort_updates: &watch::Sender<ThinkingEffortSupport>,
    support: ThinkingEffortSupport,
) {
    effort_updates.send_if_modified(|current| {
        if *current == support {
            false
        } else {
            *current = support;
            true
        }
    });
}

fn publish_effort_state(effort: &AcpEffortState, config_options: &[SessionConfigOption]) {
    let capability = extract_effort_capability(config_options);
    replace_effort_state(effort, capability);
}

fn replace_effort_state(
    effort: &AcpEffortState,
    capability: Option<ThinkingEffortCapability>,
) -> Option<ThinkingEffortCapability> {
    let mut state = effort.capability.lock().unwrap();
    let previous = std::mem::replace(&mut *state, capability.clone());
    publish_effort_support(
        &effort.updates,
        capability.map_or(
            ThinkingEffortSupport::Unsupported,
            ThinkingEffortSupport::Options,
        ),
    );
    previous
}

/// Map a goose effort value onto the agent's advertised vocabulary. Values goose
/// and the agent share pass through; goose's own enum values map onto their
/// closest agent equivalent. Anything else yields `None` so we never send a
/// value the agent would reject.
pub(crate) fn map_effort_value(
    capability: &ThinkingEffortCapability,
    value: &str,
) -> Option<String> {
    let offered = |candidate: &str| {
        capability
            .values
            .iter()
            .find(|option| option.value.eq_ignore_ascii_case(candidate))
            .map(|option| option.value.clone())
    };

    offered(value).or_else(|| {
        let synonyms: &[&str] = match value.to_lowercase().as_str() {
            // Harnesses that always reason have no "off"; their default is the
            // closest thing to not forcing an effort level.
            "off" => &["default"],
            "max" => &["xhigh"],
            "xhigh" => &["max"],
            _ => &[],
        };
        synonyms.iter().find_map(|candidate| offered(candidate))
    })
}

/// Resolve the goose-side thinking effort to send to the agent: the session's
/// persisted pick wins, then the global default, each mapped into the agent's
/// vocabulary. `None` leaves the agent on its own current value. Shared with the
/// config menu so the advertised selection is the applied one — a persisted pick
/// the agent no longer offers (its selector was rebuilt by a model switch) falls
/// back to the global on both sides. The unmappable pick is deliberately left
/// persisted: it becomes honorable again if the user switches back.
pub(super) fn resolve_effort_value(
    capability: &ThinkingEffortCapability,
    model_config: &ModelConfig,
) -> Option<String> {
    model_config
        .request_param::<String>(THINKING_EFFORT_PARAM)
        .and_then(|value| map_effort_value(capability, &value))
        .or_else(|| {
            Config::global()
                .get_goose_thinking_effort()
                .and_then(|effort| map_effort_value(capability, &effort.to_string()))
        })
}

/// Separate a value the agent evaluated and refused from an operational failure.
/// Only an agent that actually processed the request answers with the JSON-RPC
/// `invalid_params` code; the client library synthesizes `internal_error` for a
/// dead subprocess or dropped connection, and goose's own send failures carry no
/// ACP error at all.
fn effort_option_error(value: &str, error: anyhow::Error) -> ProviderError {
    match error.downcast_ref::<agent_client_protocol::Error>() {
        Some(acp_error) if acp_error.code == agent_client_protocol::ErrorCode::InvalidParams => {
            ProviderError::InvalidValue(format!(
                "Agent rejected thinking effort '{value}': {acp_error}"
            ))
        }
        _ => ProviderError::RequestFailed(format!("Failed to set ACP effort option: {error}")),
    }
}

fn reverse_mode_mapping(
    mode_mapping: &HashMap<GooseMode, Vec<String>>,
) -> HashMap<String, Vec<GooseMode>> {
    let mut reverse: HashMap<String, Vec<GooseMode>> = HashMap::new();
    for (mode, ids) in mode_mapping {
        for id in ids {
            reverse.entry(id.clone()).or_default().push(*mode);
        }
    }
    reverse
}

fn resolve_mode(
    reverse_modes: &HashMap<String, Vec<GooseMode>>,
    mode_id: &str,
    current: &Arc<Mutex<GooseMode>>,
) -> Option<GooseMode> {
    let candidates = reverse_modes.get(mode_id)?;
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }
    let current = current.lock().ok()?;
    if candidates.contains(&*current) {
        Some(*current)
    } else {
        Some(candidates[0])
    }
}

fn permission_decision_from_mode(goose_mode: GooseMode) -> Option<PermissionDecision> {
    match goose_mode {
        GooseMode::Auto => Some(PermissionDecision::AllowOnce),
        GooseMode::Approve | GooseMode::SmartApprove => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::extension::Envs;
    use crate::conversation::message::InferenceMetadata;
    use agent_client_protocol::schema::v1::{
        ConfigOptionUpdate, ErrorCode, SessionConfigSelectGroup, SessionConfigSelectOption,
        SessionMode, SessionModeId,
    };

    use test_case::test_case;

    fn prompt_text(block: &ContentBlock) -> &str {
        match block {
            ContentBlock::Text(text) => &text.text,
            _ => panic!("expected text block"),
        }
    }

    fn acp_error_code(error: &anyhow::Error) -> Option<ErrorCode> {
        error.chain().find_map(|source| {
            source
                .downcast_ref::<agent_client_protocol::Error>()
                .map(|error| error.code)
        })
    }

    /// The prompt as `stream` builds it on a first prompt, with a budget generous
    /// enough that nothing is dropped. Memo bounding is covered in `acp::handoff`.
    async fn prompt_with_handoff(messages: &[Message]) -> Vec<ContentBlock> {
        let counter = crate::token_counter::create_token_counter().await.unwrap();
        let memo = last_user_message_index(messages)
            .and_then(|index| build_handoff_context_memo(&messages[..index], 50_000, &counter));
        messages_to_prompt(messages, memo)
    }

    #[test]
    fn startup_cleanup_does_not_block_while_the_client_loop_stops() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let client_thread = std::thread::spawn(move || release_rx.recv().unwrap());
        let guard = ClientLoopGuard {
            tx: None,
            cancel_tx: None,
            thread: Some(client_thread),
        };
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let drop_thread = std::thread::spawn(move || {
            drop(guard);
            dropped_tx.send(()).unwrap();
        });

        let returned_without_joining = dropped_rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_ok();
        release_tx.send(()).unwrap();
        drop_thread.join().unwrap();

        assert!(returned_without_joining);
    }

    /// Starts `script` the way goose starts an agent, in a process group of its
    /// own, and returns it with the pid of the helper it prints on its first line.
    #[cfg(unix)]
    async fn spawn_agent_with_helper(script: &str) -> (Child, libc::pid_t) {
        use tokio::io::AsyncBufReadExt;
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        configure_subprocess(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        (child, line.trim().parse().unwrap())
    }

    #[cfg(unix)]
    async fn wait_until_gone(pid: libc::pid_t) -> bool {
        for _ in 0..100 {
            // SAFETY: signal 0 only probes whether the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_the_agent_lets_it_end_its_own_children() {
        let (mut child, helper) = spawn_agent_with_helper(
            "sleep 60 & helper=$!; trap 'kill $helper; exit 0' TERM; echo $helper; wait",
        )
        .await;
        let started = std::time::Instant::now();

        stop_agent_process(&mut child, Duration::from_secs(5)).await;

        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(wait_until_gone(helper).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_the_agent_kills_a_child_it_left_running() {
        let (mut child, helper) = spawn_agent_with_helper(
            "sh -c 'trap \"\" TERM; exec sleep 60' & echo $!; trap 'exit 0' TERM; wait",
        )
        .await;

        stop_agent_process(&mut child, Duration::from_millis(300)).await;

        assert!(wait_until_gone(helper).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_the_agent_kills_it_when_it_ignores_the_request() {
        let (mut child, helper) =
            spawn_agent_with_helper("trap '' TERM; sleep 60 & echo $!; wait").await;
        let agent = child.id().unwrap() as libc::pid_t;

        stop_agent_process(&mut child, Duration::from_millis(300)).await;

        assert!(wait_until_gone(agent).await);
        assert!(wait_until_gone(helper).await);
    }

    #[test]
    fn provider_drop_closes_requests_without_forcing_cancellation() {
        let (tx, mut rx) = mpsc::channel(1);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let (graceful_tx, graceful_rx) = std::sync::mpsc::channel();
        let client_thread = std::thread::spawn(move || {
            while rx.blocking_recv().is_some() {}
            graceful_tx
                .send(matches!(
                    cancel_rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ))
                .unwrap();
        });
        let (mut provider, _) = test_provider_with_tx(Some(tx));
        provider.cancel_tx = Some(cancel_tx);
        provider.loop_thread = Some(client_thread);

        drop(provider);

        assert!(graceful_rx.recv().unwrap());
    }

    #[test]
    fn session_new_error_preserves_auth_required_code() {
        let error = acp_method_error(
            AGENT_METHOD_NAMES.session_new,
            agent_client_protocol::Error::auth_required(),
        );

        assert_eq!(
            error.to_string(),
            "ACP session/new failed: Authentication required"
        );
        assert_eq!(acp_error_code(&error), Some(ErrorCode::AuthRequired));
    }

    #[test]
    fn session_new_error_preserves_non_authentication_code() {
        let error = acp_method_error(
            AGENT_METHOD_NAMES.session_new,
            agent_client_protocol::Error::internal_error(),
        );

        assert_eq!(acp_error_code(&error), Some(ErrorCode::InternalError));
    }

    #[tokio::test]
    async fn prompt_error_update_preserves_auth_required_code() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(AcpUpdate::Error(
            agent_client_protocol::Error::auth_required().data("sign in"),
        ))
        .await
        .unwrap();

        let AcpUpdate::Error(error) = rx.recv().await.unwrap() else {
            panic!("expected ACP error update");
        };
        assert_eq!(error.code, ErrorCode::AuthRequired);
        assert_eq!(error.data, Some(serde_json::json!("sign in")));
    }

    #[test]
    fn prompt_auth_error_maps_to_provider_authentication() {
        let error = provider_error_from_acp(agent_client_protocol::Error::auth_required());

        assert!(matches!(error, ProviderError::Authentication(_)));
    }

    #[test]
    fn prompt_internal_error_remains_request_failed() {
        let error = provider_error_from_acp(agent_client_protocol::Error::internal_error());

        assert!(matches!(error, ProviderError::RequestFailed(_)));
    }

    fn test_provider() -> (AcpProvider, ModelConfig) {
        test_provider_with_tx(None)
    }

    /// Switching backend makes the agent recreate its query, which drops the
    /// pinned model — the harness then answers on its own default model
    /// instead. Only re-sending the model prevents that, and the guard against
    /// redundant sends has to be cleared for the re-send to happen.
    #[tokio::test]
    async fn switching_backend_forgets_the_applied_model() {
        let (tx, mut rx) = mpsc::channel(1);
        let (mut provider, _) = test_provider_with_tx(Some(tx));
        provider.supports_llm_backends = true;
        *provider.applied_model.lock().unwrap() = Some("claude-opus-5[1m]".to_string());

        let agent = tokio::spawn(async move {
            let Some(ClientRequest::SetLlmBackend { response_tx, .. }) = rx.recv().await else {
                panic!("expected a backend switch");
            };
            response_tx.send(Ok(())).unwrap();
        });

        provider.switch_llm_backend(None).await.unwrap();
        agent.await.unwrap();

        assert_eq!(*provider.applied_model.lock().unwrap(), None);
    }

    fn test_provider_with_tx(
        tx: Option<mpsc::Sender<ClientRequest>>,
    ) -> (AcpProvider, ModelConfig) {
        (
            AcpProvider {
                name: "acp-test".to_string(),
                goose_mode: Arc::new(Mutex::new(GooseMode::Auto)),
                mode_mapping: HashMap::new(),
                session: Arc::new(Mutex::new(AcpSession {
                    id: SessionId::new("test-session"),
                    response: NewSessionResponse::new("test-session"),
                })),
                pending_confirmations: Arc::new(TokioMutex::new(HashMap::new())),
                pending_tool_updates: Arc::new(Mutex::new(HashMap::new())),
                handoff_context_sent: Arc::new(AtomicBool::new(false)),
                context_size: Arc::new(AtomicU64::new(0)),
                context_used: Arc::new(AtomicU64::new(0)),
                session_exhausted: Arc::new(AtomicBool::new(false)),
                out_of_band_publisher: OutOfBandMessagePublisher::default(),
                model_config_option_id: None,
                applied_model: Arc::new(Mutex::new(None)),
                effort: AcpEffortState::new(),
                activity: AcpActivity::default(),
                supports_llm_backends: false,
                llm_backend: Mutex::new(None),
                spawn_backend: None,
                model_setups_in_flight: Arc::default(),
                cancel_epoch: Arc::new(AtomicU64::new(1)),
                cancelled_scopes: Arc::new(Mutex::new(HashSet::new())),
                active_prompt_epoch: Arc::new(AtomicU64::new(0)),
                cancel_notify: Arc::new(tokio::sync::Notify::new()),
                tx,
                cancel_tx: None,
                loop_thread: None,
                agent_cx: Arc::new(OnceLock::new()),
                supports_steering: false,
                prompt_response_tx: Arc::new(Mutex::new(None)),
            },
            ModelConfig::new("test-model"),
        )
    }

    #[tokio::test]
    async fn messages_to_prompt_without_prior_history_preserves_current_prompt() {
        let messages = vec![Message::user().with_text("current request")];

        let blocks = prompt_with_handoff(&messages).await;

        assert_eq!(blocks.len(), 1);
        assert_eq!(prompt_text(&blocks[0]), "current request");
    }

    #[tokio::test]
    async fn messages_to_prompt_prepends_handoff_context_before_latest_user() {
        let messages = vec![
            Message::user().with_text("inspect src/lib.rs"),
            Message::assistant()
                .with_text("I found the file")
                .with_tool_request("call-1", Ok(CallToolRequestParams::new("read_file"))),
            Message::user().with_tool_response(
                "call-1",
                Ok(CallToolResult::success(vec![RmcpContent::text(
                    "file contents",
                )])),
            ),
            Message::user().with_text("continue from there"),
        ];

        let blocks = prompt_with_handoff(&messages).await;

        assert_eq!(blocks.len(), 2);
        let memo = prompt_text(&blocks[0]);
        assert!(memo.starts_with(
            "Conversation context from goose before this ACP provider session was created:"
        ));
        assert!(memo.contains("[user]: inspect src/lib.rs"));
        assert!(memo.contains("[assistant]: I found the file"));
        assert!(memo.contains("tool_request(read_file):"));
        assert!(memo.contains("tool_response: file contents"));
        assert!(memo.contains("Current user request follows."));
        assert_eq!(prompt_text(&blocks[1]), "continue from there");
    }

    #[tokio::test]
    async fn messages_to_prompt_skips_turn_context_events() {
        use crate::conversation::message::MessageMetadata;

        let turn_context = |text: &str| {
            Message::user()
                .with_text(text)
                .with_metadata(MessageMetadata::agent_only().with_turn_context())
        };
        let messages = vec![
            Message::user().with_text("inspect src/lib.rs"),
            turn_context("<turn-context>old cwd /repo</turn-context>"),
            Message::assistant().with_text("I found the file"),
            Message::user().with_text("continue from there"),
            turn_context("<turn-context>new cwd /repo</turn-context>"),
        ];

        let blocks = prompt_with_handoff(&messages).await;

        assert_eq!(blocks.len(), 2);
        assert!(
            !prompt_text(&blocks[0]).contains("turn-context"),
            "handoff memo must not include turn-context events"
        );
        assert_eq!(
            prompt_text(&blocks[1]),
            "continue from there",
            "the current prompt must be the user's request, not a trailing turn-context event"
        );
    }

    #[test]
    fn messages_to_prompt_sends_slash_commands_without_merged_turn_context() {
        let turn_context =
            "<turn-context>\n<working-directory>/repo</working-directory>\n</turn-context>";
        let merged = |prompt: &str| vec![Message::user().with_text(prompt).with_text(turn_context)];

        let command = messages_to_prompt(&merged("/compact"), None);
        assert_eq!(
            command.len(),
            1,
            "a slash command must reach the agent alone"
        );
        assert_eq!(prompt_text(&command[0]), "/compact");

        let prose = messages_to_prompt(&merged("compact this, please"), None);
        assert_eq!(prose.len(), 2, "ordinary prompts keep their turn context");
    }

    #[tokio::test]
    async fn messages_to_prompt_drops_user_only_acp_rows_from_handoff() {
        let user_only = TextContent::new("SECRET_USER_ONLY")
            .annotations(AcpAnnotations::new().audience(vec![AcpRole::User]));
        let messages = vec![
            Message::user().with_text("visible prior"),
            acp_text_update_message(user_only, "acp-message".to_string(), 123),
            Message::user().with_text("current request"),
        ];

        let blocks = prompt_with_handoff(&messages).await;

        assert_eq!(blocks.len(), 2);
        let memo = prompt_text(&blocks[0]);
        assert!(memo.contains("visible prior"));
        assert!(!memo.contains("SECRET_USER_ONLY"));
        assert!(!memo.contains("<empty message>"));
        assert_eq!(prompt_text(&blocks[1]), "current request");
    }

    #[tokio::test]
    async fn messages_to_prompt_keeps_latest_user_images_after_handoff_memo() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user()
                .with_image("base64-image", "image/png")
                .with_text("describe this"),
        ];

        let blocks = prompt_with_handoff(&messages).await;

        assert_eq!(blocks.len(), 3);
        assert!(prompt_text(&blocks[0]).contains("[assistant]: prior answer"));
        match &blocks[1] {
            ContentBlock::Image(image) => {
                assert_eq!(image.data, "base64-image");
                assert_eq!(image.mime_type, "image/png");
            }
            _ => panic!("expected image block"),
        }
        assert_eq!(prompt_text(&blocks[2]), "describe this");
    }

    #[tokio::test]
    async fn messages_to_prompt_excludes_user_only_current_and_handoff_content() {
        use rmcp::model::{Annotations, TextContent};

        fn user_only_text(text: &str) -> MessageContent {
            MessageContent::Text(
                TextContent::new(text)
                    .with_annotations(Annotations::default().with_audience(vec![Role::User])),
            )
        }

        let messages = vec![
            Message::user()
                .with_text("visible prior")
                .with_content(user_only_text("SECRET_PRIOR")),
            Message::user()
                .with_text("visible current")
                .with_content(user_only_text("SECRET_CURRENT")),
        ];

        let rendered = prompt_with_handoff(&messages)
            .await
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(rendered.contains("visible prior"));
        assert!(rendered.contains("visible current"));
        assert!(!rendered.contains("SECRET_PRIOR"));
        assert!(!rendered.contains("SECRET_CURRENT"));
    }

    #[tokio::test]
    async fn messages_to_prompt_drops_handoff_when_current_content_is_user_only() {
        use rmcp::model::{Annotations, TextContent};

        let current = MessageContent::Text(
            TextContent::new("user-only")
                .with_annotations(Annotations::default().with_audience(vec![Role::User])),
        );
        let messages = vec![
            Message::assistant().with_text("prior context"),
            Message::user().with_content(current),
        ];

        assert!(prompt_with_handoff(&messages).await.is_empty());
    }

    #[tokio::test]
    async fn stream_skips_user_only_prompt_without_claiming_handoff_context() {
        use futures::StreamExt;
        use rmcp::model::{Annotations, TextContent};

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let current = MessageContent::Text(
            TextContent::new("user-only")
                .with_annotations(Annotations::default().with_audience(vec![Role::User])),
        );
        let messages = vec![
            Message::assistant().with_text("prior context"),
            Message::user().with_content(current),
        ];

        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();

        assert!(stream.next().await.is_none());
        assert!(rx.try_recv().is_err());
        assert!(!provider.handoff_context_sent.load(Ordering::Acquire));
    }

    fn collect_published(publisher: &OutOfBandMessagePublisher) -> Arc<Mutex<Vec<Message>>> {
        let published = Arc::new(Mutex::new(Vec::new()));
        let sink = published.clone();
        publisher.set_callback(Arc::new(move |message| {
            sink.lock().unwrap().push(message);
        }));
        published
    }

    #[test]
    fn out_of_band_publisher_coalesces_a_run_and_starts_a_new_one_after_a_turn() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        publisher.publish(AcpUpdate::Text(TextContent::new("the build "), None));
        publisher.publish(AcpUpdate::Text(TextContent::new("passed"), None));
        publisher.end_run();
        publisher.publish(AcpUpdate::Text(
            TextContent::new("and so did the tests"),
            None,
        ));

        let published = published.lock().unwrap();
        let texts: Vec<String> = published.iter().map(|m| m.as_concat_text()).collect();
        assert_eq!(texts, vec!["the build ", "passed", "and so did the tests"]);
        assert_eq!(published[0].id, published[1].id);
        assert_ne!(published[1].id, published[2].id);
    }

    #[test]
    fn out_of_band_publisher_keeps_thoughts_out_of_agent_visible_history() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        publisher.publish(AcpUpdate::Thought("still waiting".to_string(), None));

        let published = published.lock().unwrap();
        assert_eq!(published.len(), 1);
        assert!(!published[0].is_agent_visible());
    }

    /// A background subagent's tool calls land in the middle of the main
    /// agent's reply. They must not split the reply into several bubbles, and
    /// they keep their attribution so a client can tell them apart.
    #[tokio::test]
    async fn subagent_tool_calls_do_not_split_the_main_reply() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![Message::user().with_text("write it up")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };

        let subagent = Some("toolu_agent".to_string());
        let updates = vec![
            AcpUpdate::Text(TextContent::new("and it mat"), None),
            AcpUpdate::ToolCallStart {
                id: "sub-call".to_string(),
                name: "git grep".to_string(),
                kind: ToolKind::Execute,
                raw_input: None,
                parent_tool_call_id: subagent.clone(),
            },
            AcpUpdate::ToolCallComplete {
                id: "sub-call".to_string(),
                raw_output: None,
                content: None,
                is_error: false,
                parent_tool_call_id: subagent,
                compaction: false,
            },
            AcpUpdate::Text(TextContent::new("ters: a lot"), None),
            AcpUpdate::ToolCallStart {
                id: "own-call".to_string(),
                name: "ls".to_string(),
                kind: ToolKind::Execute,
                raw_input: None,
                parent_tool_call_id: None,
            },
            AcpUpdate::Text(TextContent::new("after my own call"), None),
            AcpUpdate::Complete(StopReason::EndTurn, None),
        ];
        for update in updates {
            response_tx.send(update).await.unwrap();
        }

        let mut yielded = Vec::new();
        while let Some(item) = stream.next().await {
            if let (Some(message), _) = item.unwrap() {
                yielded.push(message);
            }
        }

        let text_ids: Vec<(String, String)> = yielded
            .iter()
            .filter(|m| !m.as_concat_text().is_empty())
            .map(|m| (m.as_concat_text(), m.id.clone().unwrap()))
            .collect();
        assert_eq!(text_ids.len(), 3);
        assert_eq!(
            text_ids[0].1, text_ids[1].1,
            "text around a subagent call must stay in one message"
        );
        assert_ne!(
            text_ids[1].1, text_ids[2].1,
            "the main agent's own tool call still starts a new message"
        );

        let sub_request = yielded
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|content| match content {
                MessageContent::ToolRequest(request) if request.id == "sub-call" => Some(request),
                _ => None,
            })
            .expect("the subagent call is still shown");
        assert_eq!(
            sub_request.tool_meta.as_ref().unwrap()[TOOL_META_ACP_PARENT_TOOL_CALL_KEY],
            "toolu_agent"
        );
    }

    #[test]
    fn subagent_parent_is_read_from_claude_code_meta() {
        let meta: agent_client_protocol::schema::v1::Meta = serde_json::from_value(
            serde_json::json!({ "claudeCode": { "parentToolUseId": "toolu_1", "toolName": "Bash" } }),
        )
        .unwrap();
        assert_eq!(
            subagent_parent_tool_call_id(Some(&meta)).as_deref(),
            Some("toolu_1")
        );

        let own: agent_client_protocol::schema::v1::Meta =
            serde_json::from_value(serde_json::json!({ "claudeCode": { "toolName": "Bash" } }))
                .unwrap();
        assert_eq!(subagent_parent_tool_call_id(Some(&own)), None);
        assert_eq!(subagent_parent_tool_call_id(None), None);
    }

    #[test]
    fn a_subagent_tool_call_does_not_end_the_out_of_band_text_run() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        publisher.publish(AcpUpdate::Text(TextContent::new("the build "), None));
        publisher.publish(AcpUpdate::ToolCallStart {
            id: "sub-call".to_string(),
            name: "git grep".to_string(),
            kind: ToolKind::Execute,
            raw_input: None,
            parent_tool_call_id: Some("toolu_agent".to_string()),
        });
        publisher.publish(AcpUpdate::Text(TextContent::new("passed"), None));

        let published = published.lock().unwrap();
        assert_eq!(published.len(), 3);
        assert_eq!(published[0].id, published[2].id);
    }

    #[test]
    fn an_announcement_made_mid_stream_is_not_described_yet() {
        let mut start = PendingToolCallStart {
            name: "Terminal".to_string(),
            kind: ToolKind::Execute,
            raw_input: Some(serde_json::json!({})),
            parent_tool_call_id: None,
        };
        assert!(
            !start.is_described(),
            "an empty input object is what the agent sends while the input is still streaming"
        );

        start.raw_input = None;
        assert!(!start.is_described(), "no input describes nothing either");

        start.raw_input = Some(serde_json::json!({ "command": "composer phpstan" }));
        assert!(start.is_described());
    }

    #[test]
    fn refining_an_announcement_takes_the_real_title_and_input() {
        let mut start = PendingToolCallStart {
            name: "Terminal".to_string(),
            kind: ToolKind::Other,
            raw_input: Some(serde_json::json!({})),
            parent_tool_call_id: None,
        };

        start.refine(
            &agent_client_protocol::schema::v1::ToolCallUpdateFields::new()
                .title("composer phpstan")
                .kind(ToolKind::Execute)
                .raw_input(serde_json::json!({ "command": "composer phpstan" })),
        );

        assert_eq!(start.name, "composer phpstan");
        assert_eq!(start.kind, ToolKind::Execute);
        assert!(start.is_described());

        // A later update that says nothing about the call must not undo it.
        start.refine(&agent_client_protocol::schema::v1::ToolCallUpdateFields::new());
        assert_eq!(start.name, "composer phpstan");
        assert!(start.is_described());
    }

    /// An idle agent compacts its conversation on its own. The record of that
    /// must not read as activity, or it wakes a snoozed chat.
    #[test]
    fn out_of_band_compaction_is_marked_as_agent_compaction() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        publisher.publish(AcpUpdate::ToolCallStart {
            id: "compact-1".to_string(),
            name: COMPACTION_TITLE.to_string(),
            kind: ToolKind::Think,
            raw_input: None,
            parent_tool_call_id: None,
        });
        publisher.publish(AcpUpdate::ToolCallComplete {
            id: "compact-1".to_string(),
            raw_output: None,
            content: None,
            is_error: false,
            parent_tool_call_id: None,
            compaction: true,
        });
        publisher.publish(AcpUpdate::ToolCallStart {
            id: "call-1".to_string(),
            name: "Bash".to_string(),
            kind: ToolKind::Execute,
            raw_input: None,
            parent_tool_call_id: None,
        });
        publisher.publish(AcpUpdate::ToolCallComplete {
            id: "call-1".to_string(),
            raw_output: None,
            content: None,
            is_error: false,
            parent_tool_call_id: None,
            compaction: false,
        });

        let marked: Vec<bool> = published
            .lock()
            .unwrap()
            .iter()
            .map(Message::is_agent_compaction)
            .collect();
        assert_eq!(marked, [true, true, false, false]);
    }

    #[test]
    fn out_of_band_publisher_emits_the_agents_own_tool_calls() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        publisher.publish(AcpUpdate::ToolCallStart {
            id: "call-1".to_string(),
            name: "Bash".to_string(),
            kind: ToolKind::Execute,
            raw_input: Some(serde_json::json!({ "command": "just test" })),
            parent_tool_call_id: None,
        });
        publisher.publish(AcpUpdate::ToolCallComplete {
            id: "call-1".to_string(),
            raw_output: Some(serde_json::json!("all tests passed")),
            content: None,
            is_error: false,
            parent_tool_call_id: None,
            compaction: false,
        });

        let published = published.lock().unwrap();
        assert_eq!(published.len(), 2);

        let MessageContent::ToolRequest(request) = &published[0].content[0] else {
            panic!("expected a tool request");
        };
        assert_eq!(request.id, "call-1");
        let tool_meta = request
            .tool_meta
            .as_ref()
            .expect("a published tool call must carry the external_dispatch marker");
        assert_eq!(
            tool_meta[TOOL_META_EXTERNAL_DISPATCH_KEY],
            serde_json::Value::Bool(true),
            "the agent already ran this call; goose must not redispatch it"
        );

        let MessageContent::ToolResponse(response) = &published[1].content[0] else {
            panic!("expected a tool response");
        };
        assert_eq!(response.id, "call-1");
        assert!(response.tool_result.is_ok());
    }

    #[test]
    fn a_tool_call_ends_the_out_of_band_text_run() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        publisher.publish(AcpUpdate::Text(TextContent::new("running the tests"), None));
        publisher.publish(AcpUpdate::ToolCallStart {
            id: "call-1".to_string(),
            name: "Bash".to_string(),
            kind: ToolKind::Execute,
            raw_input: None,
            parent_tool_call_id: None,
        });
        publisher.publish(AcpUpdate::Text(TextContent::new("they passed"), None));

        let published = published.lock().unwrap();
        assert_eq!(published.len(), 3);
        assert_ne!(
            published[0].id, published[2].id,
            "text on either side of a tool call must not coalesce into one bubble"
        );
    }

    #[tokio::test]
    async fn stream_recovers_text_chunks_that_trail_the_prompt_response() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));

        let messages = vec![Message::user().with_text("hello")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();

        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };

        response_tx
            .send(AcpUpdate::Complete(StopReason::EndTurn, None))
            .await
            .unwrap();
        response_tx
            .send(AcpUpdate::Text(TextContent::new("late reply"), None))
            .await
            .unwrap();
        drop(response_tx);

        let mut messages = Vec::new();
        while let Some(item) = stream.next().await {
            let (message, usage) = item.unwrap();
            assert!(usage.is_none());
            if let Some(message) = message {
                messages.push(message);
            }
        }

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].as_concat_text(), "late reply");
    }

    #[tokio::test]
    async fn stream_ends_at_complete_when_the_turn_produced_content() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));

        let messages = vec![Message::user().with_text("hello")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();

        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };

        response_tx
            .send(AcpUpdate::Text(TextContent::new("reply"), None))
            .await
            .unwrap();
        response_tx
            .send(AcpUpdate::Complete(StopReason::EndTurn, None))
            .await
            .unwrap();
        response_tx
            .send(AcpUpdate::Text(
                TextContent::new("after the turn ended"),
                None,
            ))
            .await
            .unwrap();
        drop(response_tx);

        let mut messages = Vec::new();
        while let Some(item) = stream.next().await {
            let (message, usage) = item.unwrap();
            assert!(usage.is_none());
            if let Some(message) = message {
                messages.push(message);
            }
        }

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].as_concat_text(), "reply");
    }

    #[tokio::test]
    async fn text_arriving_after_a_turn_ends_becomes_an_out_of_band_message() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let published = collect_published(&provider.out_of_band_publisher);

        let messages = vec![Message::user().with_text("run the build")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };

        response_tx
            .send(AcpUpdate::Text(
                TextContent::new("waiting on the build"),
                None,
            ))
            .await
            .unwrap();
        response_tx
            .send(AcpUpdate::Complete(StopReason::EndTurn, None))
            .await
            .unwrap();
        while stream.next().await.is_some() {}
        drop(stream);

        deliver_or_publish(
            Some(&response_tx),
            &provider.out_of_band_publisher,
            AcpUpdate::Text(TextContent::new("the build passed"), None),
        )
        .await;

        let published = published.lock().unwrap();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].as_concat_text(), "the build passed");
    }

    #[tokio::test]
    async fn text_delivered_to_a_live_turn_is_not_republished() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let published = collect_published(&provider.out_of_band_publisher);

        let messages = vec![Message::user().with_text("hello")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };

        deliver_or_publish(
            Some(&response_tx),
            &provider.out_of_band_publisher,
            AcpUpdate::Text(TextContent::new("late reply"), None),
        )
        .await;
        response_tx
            .send(AcpUpdate::Complete(StopReason::EndTurn, None))
            .await
            .unwrap();
        drop(response_tx);

        let mut turn_messages = Vec::new();
        while let Some(item) = stream.next().await {
            if let (Some(message), _) = item.unwrap() {
                turn_messages.push(message);
            }
        }

        assert_eq!(turn_messages.len(), 1);
        assert_eq!(turn_messages[0].as_concat_text(), "late reply");
        assert!(published.lock().unwrap().is_empty());
    }

    /// A resumed ACP session replays its whole conversation as updates before
    /// goose prompts; republishing those would duplicate the conversation.
    #[tokio::test]
    async fn updates_arriving_before_any_turn_are_not_published() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);

        deliver_or_publish(
            None,
            &publisher,
            AcpUpdate::Text(TextContent::new("replayed history"), None),
        )
        .await;

        assert!(published.lock().unwrap().is_empty());
    }

    #[test]
    fn live_acp_text_update_preserves_assistant_only_audience() {
        let text = TextContent::new("assistant-only")
            .annotations(AcpAnnotations::new().audience(vec![AcpRole::Assistant]));

        let message = acp_text_update_message(text, "message-id".to_string(), 123);

        let MessageContent::Text(text) = &message.content[0] else {
            panic!("expected text content");
        };
        let audience = text
            .annotations
            .as_ref()
            .and_then(|a| a.audience.as_ref())
            .expect("audience annotation should survive");
        assert!(audience.contains(&Role::Assistant));
        assert!(!audience.contains(&Role::User));
    }

    #[test]
    fn handoff_context_is_sent_only_on_first_provider_prompt() {
        let (provider, _) = test_provider();
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let first_claim = provider.claim_handoff_context(&messages);
        assert!(first_claim.first_prompt);
        assert!(first_claim.include_context);

        let second_claim = provider.claim_handoff_context(&messages);
        assert!(!second_claim.first_prompt);
        assert!(!second_claim.include_context);
    }

    #[test]
    fn first_prompt_without_history_still_marks_handoff_context_sent() {
        let (provider, _) = test_provider();
        let first_prompt = vec![Message::user().with_text("new conversation")];
        let later_prompt_with_history = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let first_claim = provider.claim_handoff_context(&first_prompt);
        assert!(first_claim.first_prompt);
        assert!(!first_claim.include_context);

        let later_claim = provider.claim_handoff_context(&later_prompt_with_history);
        assert!(!later_claim.first_prompt);
        assert!(!later_claim.include_context);
    }

    #[tokio::test]
    async fn resume_replaces_session_and_skips_handoff() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        let (tx, mut rx) = mpsc::channel(3);
        let provider = test_provider_with_model_option(tx, Some("configured-model".to_string()));

        let handle = tokio::spawn(async move {
            provider.resume("saved-session").await.unwrap();
            provider
        });

        let ClientRequest::LoadSession {
            session_id,
            response_tx,
        } = rx.recv().await.expect("expected session/load")
        else {
            panic!("expected session/load");
        };
        assert_eq!(session_id.to_string(), "saved-session");
        response_tx
            .send(Ok(NewSessionResponse::new("saved-session").config_options(
                vec![SessionConfigOption::select(
                    "model",
                    "Model",
                    "session-model",
                    effort_select_options(&["session-model", "configured-model"]),
                )
                .category(SessionConfigOptionCategory::Model)],
            )))
            .unwrap();

        let ClientRequest::CloseSession { session_id } =
            rx.recv().await.expect("expected temporary session close")
        else {
            panic!("expected temporary session close");
        };
        assert_eq!(session_id.to_string(), "test-session");

        let provider = handle.await.unwrap();
        assert_eq!(
            provider.provider_session_id().as_deref(),
            Some("saved-session")
        );

        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let claim = provider.claim_handoff_context(&messages);
        assert!(!claim.first_prompt);
        assert!(!claim.include_context);

        let handle = tokio::spawn(async move {
            provider
                .apply_model_if_changed("configured-model")
                .await
                .unwrap();
        });
        assert_eq!(
            expect_set_config_option(&mut rx).await,
            ("model".to_string(), "configured-model".to_string())
        );
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn context_exhausted_error_replaces_session_and_rearms_handoff() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(4);
        let (provider, model) = test_provider_with_tx(Some(tx));
        provider.handoff_context_sent.store(true, Ordering::Release);

        let messages = vec![Message::user().with_text("current request")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();

        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };
        let mut error = agent_client_protocol::Error::internal_error();
        error.message = "Internal error: Prompt is too long".to_string();
        response_tx
            .send(AcpUpdate::Error(
                error.data(serde_json::json!({"errorKind": "invalid_request"})),
            ))
            .await
            .unwrap();

        let error = stream
            .next()
            .await
            .expect("expected stream error")
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::ContextLengthExceeded(_)),
            "expected ContextLengthExceeded, got {error:?}"
        );
        assert!(provider.session_exhausted.load(Ordering::Acquire));

        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("retry request"),
        ];
        let (stream_result, _) = tokio::join!(provider.stream(&model, "", &messages, &[]), async {
            let ClientRequest::NewSession { response_tx } =
                rx.recv().await.expect("expected session/new")
            else {
                panic!("expected session/new");
            };
            response_tx
                .send(Ok(NewSessionResponse::new("fresh-session")))
                .unwrap();

            let ClientRequest::CloseSession { session_id } =
                rx.recv().await.expect("expected exhausted session close")
            else {
                panic!("expected exhausted session close");
            };
            assert_eq!(session_id.to_string(), "test-session");

            let ClientRequest::Prompt {
                content,
                response_tx,
                ..
            } = rx.recv().await.expect("expected retry prompt")
            else {
                panic!("expected retry prompt");
            };
            let text: String = content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect();
            assert!(
                text.contains("prior answer"),
                "retry prompt should carry the handoff memo: {text}"
            );
            response_tx
                .send(AcpUpdate::Complete(StopReason::EndTurn, None))
                .await
                .unwrap();
        });
        let mut stream = stream_result.unwrap();
        assert!(stream.next().await.is_none());
        assert_eq!(
            provider.provider_session_id().as_deref(),
            Some("fresh-session")
        );
        assert!(!provider.session_exhausted.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn resume_re_pins_the_model_on_the_new_session() {
        let (tx, mut rx) = mpsc::channel(2);
        let provider = test_provider_with_model_option(tx, Some("pinned-model".to_string()));

        let handle = tokio::spawn(async move {
            provider.resume("saved-session").await.unwrap();
            provider
        });

        let ClientRequest::LoadSession { response_tx, .. } =
            rx.recv().await.expect("expected session/load")
        else {
            panic!("expected session/load");
        };
        response_tx
            .send(Ok(NewSessionResponse::new("saved-session")))
            .unwrap();

        let ClientRequest::CloseSession { .. } =
            rx.recv().await.expect("expected temporary session close")
        else {
            panic!("expected temporary session close");
        };

        let provider = handle.await.unwrap();
        assert_eq!(*provider.applied_model.lock().unwrap(), None);

        // The model has not changed, but the resumed session has never been
        // told about it, so it goes over the wire again.
        let handle =
            tokio::spawn(async move { provider.apply_model_if_changed("pinned-model").await });

        match rx.recv().await.expect("expected the model to be re-pinned") {
            ClientRequest::SetConfigOption {
                config_id,
                value,
                response_tx,
                ..
            } => {
                assert_eq!(config_id, "model");
                assert_eq!(value, "pinned-model");
                let _ = response_tx.send(Ok(()));
            }
            _ => panic!("unexpected request kind"),
        }

        handle.await.unwrap().unwrap();
    }

    #[test]
    fn context_tokens_prefers_the_agents_context_reading() {
        let context_used = AtomicU64::new(0);
        assert_eq!(context_tokens(&context_used, 684_839), 684_839);

        context_used.store(176_698, Ordering::Relaxed);
        assert_eq!(context_tokens(&context_used, 684_839), 176_698);
    }

    #[test]
    fn live_context_tokens_reports_the_agents_latest_reading() {
        let (provider, _model) = test_provider();
        assert_eq!(provider.live_context_tokens(), None);

        provider.context_used.store(53_209, Ordering::Relaxed);
        assert_eq!(provider.live_context_tokens(), Some(53_209));
    }

    #[tokio::test]
    async fn get_context_limit_surfaces_captured_context_size() {
        let (provider, model) = test_provider();
        assert_eq!(
            provider.get_context_limit(&model.model_name, None).await,
            oi_kit_providers::model::DEFAULT_CONTEXT_LIMIT
        );

        provider.context_size.store(200_000, Ordering::Relaxed);
        assert_eq!(
            provider.get_context_limit(&model.model_name, None).await,
            200_000
        );
    }

    #[tokio::test]
    async fn handoff_budget_honors_global_context_limit_override() {
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", Some("64"))]);
        let (provider, model) = test_provider();
        provider.context_size.store(200_000, Ordering::Relaxed);
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let current_prompt = vec![ContentBlock::Text(TextContent::new("current request"))];

        assert!(
            provider
                .bounded_handoff_memo(&model, &messages, &current_prompt)
                .await
                .is_none(),
            "the global limit should leave too little room for a handoff memo"
        );
    }

    #[tokio::test]
    async fn streamed_error_after_bare_retry_consumes_handoff_context() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let (next_content_tx, next_content_rx) = oneshot::channel();

        // Serve the first prompt and its memo-free retry like a harness that accepts the
        // request but fails while processing it, then capture the following turn.
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Some(ClientRequest::Prompt { response_tx, .. }) = rx.recv().await {
                    let _ = response_tx
                        .send(AcpUpdate::Error(
                            agent_client_protocol::Error::internal_error().data("prompt too large"),
                        ))
                        .await;
                }
            }
            if let Some(ClientRequest::Prompt {
                content,
                response_tx,
                ..
            }) = rx.recv().await
            {
                let _ = next_content_tx.send(content);
                let _ = response_tx
                    .send(AcpUpdate::Complete(StopReason::EndTurn, None))
                    .await;
            }
        });

        let mut first_stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let first = first_stream.next().await;
        assert!(
            matches!(first, Some(Err(ProviderError::RequestFailed(_)))),
            "expected streamed error, got {first:?}"
        );

        let mut next_stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let next_content = next_content_rx.await.unwrap();
        assert_eq!(
            next_content.len(),
            1,
            "a rejected memo must not be rebuilt on the next turn"
        );
        assert_eq!(prompt_text(&next_content[0]), "current request");
        assert!(next_stream.next().await.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_first_prompt_rolls_back_handoff_context_claim() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let server = tokio::spawn(async move {
            if let Some(ClientRequest::Prompt { response_tx, .. }) = rx.recv().await {
                let _ = response_tx
                    .send(AcpUpdate::Complete(StopReason::Cancelled, None))
                    .await;
            }
        });

        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        assert!(stream.next().await.is_none());
        server.await.unwrap();

        let next_claim = provider.claim_handoff_context(&messages);
        assert!(next_claim.include_context);
    }

    #[tokio::test]
    async fn refused_first_prompt_rolls_back_handoff_context_claim() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let server = tokio::spawn(async move {
            if let Some(ClientRequest::Prompt { response_tx, .. }) = rx.recv().await {
                let _ = response_tx
                    .send(AcpUpdate::Complete(StopReason::Refusal, None))
                    .await;
            }
        });

        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        assert!(stream.next().await.is_none());
        server.await.unwrap();

        let next_claim = provider.claim_handoff_context(&messages);
        assert!(next_claim.include_context);
    }

    #[tokio::test]
    async fn completed_first_prompt_commits_handoff_context_claim() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let server = tokio::spawn(async move {
            if let Some(ClientRequest::Prompt { response_tx, .. }) = rx.recv().await {
                let _ = response_tx
                    .send(AcpUpdate::Complete(StopReason::EndTurn, None))
                    .await;
            }
        });

        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        assert!(stream.next().await.is_none());
        server.await.unwrap();

        let next_claim = provider.claim_handoff_context(&messages);
        assert!(!next_claim.include_context);
    }

    #[tokio::test]
    async fn dropped_first_prompt_stream_rolls_back_handoff_context_claim() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let request = rx.recv().await;
        assert!(matches!(request, Some(ClientRequest::Prompt { .. })));
        drop(stream);

        let next_claim = provider.claim_handoff_context(&messages);
        assert!(next_claim.include_context);
    }

    #[tokio::test]
    async fn failed_first_prompt_send_without_handoff_rolls_back_claim() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![Message::user().with_text("current request")];

        let result = provider.stream(&model, "", &messages, &[]).await;

        assert!(matches!(result, Err(ProviderError::RequestFailed(_))));
        let next_claim = provider.claim_handoff_context(&messages);
        assert!(next_claim.first_prompt);
    }

    #[tokio::test]
    async fn failed_handoff_send_consumes_the_claim() {
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let result = provider.stream(&model, "", &messages, &[]).await;

        assert!(matches!(result, Err(ProviderError::RequestFailed(_))));
        let next_claim = provider.claim_handoff_context(&messages);
        assert!(
            !next_claim.include_context,
            "a memo that already failed to send must not be rebuilt"
        );
    }

    fn expect_prompt(request: ClientRequest) -> (Vec<ContentBlock>, mpsc::Sender<AcpUpdate>) {
        match request {
            ClientRequest::Prompt {
                content,
                response_tx,
                ..
            } => (content, response_tx),
            _ => panic!("expected ACP prompt request"),
        }
    }

    #[tokio::test]
    async fn rejected_handoff_prompt_retries_once_without_the_memo() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(2);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let handle = tokio::spawn(async move {
            let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
            let mut results = Vec::new();
            while let Some(item) = stream.next().await {
                results.push(item);
            }
            results
        });

        let (content, response_tx) = expect_prompt(rx.recv().await.unwrap());
        assert_eq!(content.len(), 2, "memo precedes the current prompt");
        response_tx
            .send(AcpUpdate::Error(
                agent_client_protocol::Error::invalid_request().data("Prompt is too long"),
            ))
            .await
            .unwrap();

        let (content, response_tx) = expect_prompt(rx.recv().await.unwrap());
        assert_eq!(content.len(), 1, "retry carries the current prompt only");
        assert_eq!(prompt_text(&content[0]), "current request");
        response_tx
            .send(AcpUpdate::Complete(StopReason::EndTurn, None))
            .await
            .unwrap();

        let results = handle.await.unwrap();
        assert!(results.iter().all(|item| item.is_ok()));
    }

    #[tokio::test]
    async fn rejected_retry_surfaces_the_error() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(2);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let handle = tokio::spawn(async move {
            let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
            let mut results = Vec::new();
            while let Some(item) = stream.next().await {
                results.push(item);
            }
            results
        });

        for _ in 0..2 {
            let (_, response_tx) = expect_prompt(rx.recv().await.unwrap());
            response_tx
                .send(AcpUpdate::Error(
                    agent_client_protocol::Error::invalid_request().data("Prompt is too long"),
                ))
                .await
                .unwrap();
        }

        let results = handle.await.unwrap();
        assert!(matches!(
            results.as_slice(),
            [Err(ProviderError::ContextLengthExceeded(_))]
        ));
        assert!(rx.try_recv().is_err(), "exactly one retry");
    }

    #[tokio::test]
    async fn auth_failure_surfaces_instead_of_retrying_without_the_memo() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(2);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let handle = tokio::spawn(async move {
            let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
            let mut results = Vec::new();
            while let Some(item) = stream.next().await {
                results.push(item);
            }
            results
        });

        let (_, response_tx) = expect_prompt(rx.recv().await.unwrap());
        response_tx
            .send(AcpUpdate::Error(
                agent_client_protocol::Error::auth_required(),
            ))
            .await
            .unwrap();

        // As above: a retry would leave the stream waiting on a prompt nothing serves.
        let results = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("stream ended without retrying")
            .unwrap();
        assert!(matches!(
            results.as_slice(),
            [Err(ProviderError::Authentication(_))]
        ));
        assert!(rx.try_recv().is_err(), "no retry on an auth failure");
    }

    #[tokio::test]
    async fn a_budget_too_small_for_a_memo_keeps_the_claim() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        // A window this small leaves no room for a memo beside the current prompt.
        provider.context_size.store(64, Ordering::Relaxed);
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        let server = tokio::spawn(async move {
            let Some(ClientRequest::Prompt {
                content,
                response_tx,
                ..
            }) = rx.recv().await
            else {
                return Vec::new();
            };
            let _ = response_tx
                .send(AcpUpdate::Complete(StopReason::EndTurn, None))
                .await;
            content
        });

        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        assert!(stream.next().await.is_none());
        let content = server.await.unwrap();
        assert_eq!(content.len(), 1, "no memo fit beside the prompt");

        assert!(
            provider.claim_handoff_context(&messages).include_context,
            "context that never left goose must still be handed off later"
        );
    }

    #[tokio::test]
    async fn exhausted_credits_surface_without_spending_the_handoff() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(2);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        let handle = tokio::spawn(async move {
            let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
            let mut results = Vec::new();
            while let Some(item) = stream.next().await {
                results.push(item);
            }
            (provider, results)
        });

        let (_, response_tx) = expect_prompt(rx.recv().await.unwrap());
        response_tx
            .send(AcpUpdate::Error(
                agent_client_protocol::Error::internal_error()
                    .data(serde_json::json!({ "reason": crate::acp::CREDITS_EXHAUSTED_REASON })),
            ))
            .await
            .unwrap();

        // A retry here would leave the stream waiting on a prompt nothing serves, so bound
        // the wait rather than hanging the suite on a regression.
        let (provider, results) = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .expect("stream ended without retrying")
            .unwrap();
        assert!(matches!(
            results.as_slice(),
            [Err(ProviderError::RequestFailed(_))]
        ));
        assert!(
            rx.try_recv().is_err(),
            "a spent account is not a prompt the agent refused"
        );
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];
        assert!(
            provider.claim_handoff_context(&messages).include_context,
            "the memo survives so a topped-up account still resumes the conversation"
        );
    }

    fn test_provider_with_model_option(
        tx: mpsc::Sender<ClientRequest>,
        applied_model: Option<String>,
    ) -> AcpProvider {
        let (mut provider, _) = test_provider_with_tx(Some(tx));
        provider.model_config_option_id = Some("model".to_string());
        provider.applied_model = Arc::new(Mutex::new(applied_model));
        provider
    }

    #[tokio::test]
    async fn apply_model_if_changed_sends_set_config_option_on_change() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_model_option(tx, Some("old-model".to_string()));

        let handle =
            tokio::spawn(async move { provider.apply_model_if_changed("new-model").await });

        match rx.recv().await.expect("expected a SetConfigOption request") {
            ClientRequest::SetConfigOption {
                config_id,
                value,
                response_tx,
                ..
            } => {
                assert_eq!(config_id, "model");
                assert_eq!(value, "new-model");
                let _ = response_tx.send(Ok(()));
            }
            _ => panic!("unexpected request kind"),
        }

        assert_eq!(handle.await.unwrap().unwrap().as_deref(), Some("new-model"));
    }

    #[tokio::test]
    async fn stream_continues_after_model_config_rejection() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(2);
        let (mut provider, model) = test_provider_with_tx(Some(tx));
        provider.model_config_option_id = Some("model".to_string());
        provider.applied_model = Arc::new(Mutex::new(Some("old-model".to_string())));
        let applied_model = provider.applied_model.clone();
        let messages = vec![Message::user().with_text("continue this turn")];

        let handle = tokio::spawn(async move { provider.stream(&model, "", &messages, &[]).await });

        match rx.recv().await.expect("expected a SetConfigOption request") {
            ClientRequest::SetConfigOption { response_tx, .. } => {
                let _ = response_tx.send(Err(anyhow::anyhow!(
                    "Invalid value for config option model: test-model"
                )));
            }
            _ => panic!("unexpected request kind"),
        }

        let response_tx = match rx.recv().await.expect("expected a Prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("unexpected request kind"),
        };
        let mut stream = handle.await.unwrap().unwrap();
        response_tx
            .send(AcpUpdate::Complete(
                StopReason::EndTurn,
                Some(AcpUsage::new(3, 2, 1)),
            ))
            .await
            .unwrap();

        let (_, usage) = stream.next().await.unwrap().unwrap();
        assert_eq!(usage.unwrap().model, "old-model");
        assert_eq!(applied_model.lock().unwrap().as_deref(), Some("old-model"));
    }

    #[tokio::test]
    async fn apply_model_if_changed_returns_none_after_initial_rejection() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_model_option(tx, None);

        let handle =
            tokio::spawn(async move { provider.apply_model_if_changed("new-model").await });

        match rx.recv().await.expect("expected a SetConfigOption request") {
            ClientRequest::SetConfigOption { response_tx, .. } => {
                let _ = response_tx.send(Err(anyhow::anyhow!("unsupported model")));
            }
            _ => panic!("unexpected request kind"),
        }

        assert_eq!(handle.await.unwrap().unwrap(), None);
    }

    #[tokio::test]
    async fn apply_model_if_changed_propagates_client_failure() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let provider = test_provider_with_model_option(tx, None);

        let error = provider
            .apply_model_if_changed("new-model")
            .await
            .unwrap_err();

        assert!(error.to_string().contains("ACP client is unavailable"));
    }

    /// An agent that accepts the request and then never answers used to strand
    /// the caller forever. `stream` applies the model before the first token, so
    /// hanging here is a run that neither produces output nor reports a failure.
    #[tokio::test(start_paused = true)]
    async fn apply_model_if_changed_gives_up_on_an_agent_that_never_answers() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_model_option(tx, Some("old-model".to_string()));

        let handle =
            tokio::spawn(async move { provider.apply_model_if_changed("new-model").await });

        // Hold the responder without ever answering: dropping it would close the
        // channel and resolve the wait as a cancellation instead of a timeout.
        let _responder = match rx.recv().await.expect("expected a SetConfigOption request") {
            ClientRequest::SetConfigOption { response_tx, .. } => response_tx,
            _ => panic!("unexpected request kind"),
        };

        let error = handle
            .await
            .expect("the model application task should not panic")
            .expect_err("a silent agent must not resolve as success");
        assert!(
            error
                .to_string()
                .contains("did not answer session/set_config_option"),
            "unexpected error: {error}"
        );
    }

    /// A failed attempt — a cancel abandoning it, say — has already reached
    /// the backend, so the previously applied model can no longer be trusted
    /// and the next attempt must re-send even for that same model.
    #[tokio::test]
    async fn apply_model_if_changed_reapplies_after_a_failed_attempt() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_model_option(tx, Some("old-model".to_string()));

        let fail = async {
            match rx.recv().await.expect("expected a SetConfigOption request") {
                ClientRequest::SetConfigOption { response_tx, .. } => {
                    let _ = response_tx.send(Err(anyhow::anyhow!(REPLY_CANCELLED)));
                }
                _ => panic!("unexpected request kind"),
            }
        };
        let (result, ()) =
            futures::future::join(provider.apply_model_if_changed("new-model"), fail).await;
        assert!(result.is_err());

        let reapply = async {
            match rx
                .recv()
                .await
                .expect("expected a re-applied SetConfigOption")
            {
                ClientRequest::SetConfigOption {
                    value, response_tx, ..
                } => {
                    assert_eq!(value, "old-model");
                    let _ = response_tx.send(Ok(()));
                }
                _ => panic!("unexpected request kind"),
            }
        };
        let (result, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(provider.apply_model_if_changed("old-model"), reapply),
        )
        .await
        .expect("a failed attempt must leave the applied model unknown");
        result.unwrap();
    }

    #[tokio::test]
    async fn apply_model_if_changed_skips_when_model_unchanged() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_model_option(tx, Some("same-model".to_string()));

        assert_eq!(
            provider
                .apply_model_if_changed("same-model")
                .await
                .unwrap()
                .as_deref(),
            Some("same-model")
        );

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn apply_model_if_changed_noop_without_option_id() {
        let (tx, mut rx) = mpsc::channel(1);
        let (provider, _) = test_provider_with_tx(Some(tx));

        assert_eq!(
            provider
                .apply_model_if_changed("any-model")
                .await
                .unwrap()
                .as_deref(),
            Some("any-model")
        );

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn apply_model_if_changed_skips_sentinel_model() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_model_option(tx, None);

        assert_eq!(
            provider
                .apply_model_if_changed(ACP_CURRENT_MODEL)
                .await
                .unwrap()
                .as_deref(),
            Some(ACP_CURRENT_MODEL)
        );

        assert!(rx.try_recv().is_err());
    }

    fn effort_select_options(values: &[&str]) -> Vec<SessionConfigSelectOption> {
        values
            .iter()
            .map(|value| SessionConfigSelectOption::new(value.to_string(), *value))
            .collect()
    }

    fn effort_capability(values: &[&str], current: &str) -> ThinkingEffortCapability {
        ThinkingEffortCapability {
            option_id: EFFORT_CONFIG_OPTION_ID.to_string(),
            values: values
                .iter()
                .map(|value| ThinkingEffortOption {
                    value: value.to_string(),
                    label: value.to_string(),
                })
                .collect(),
            current: Some(current.to_string()),
        }
    }

    fn test_provider_with_effort(
        tx: mpsc::Sender<ClientRequest>,
        capability: Option<ThinkingEffortCapability>,
    ) -> AcpProvider {
        let (provider, _) = test_provider_with_tx(Some(tx));
        *provider.effort.capability.lock().unwrap() = capability;
        provider
    }

    fn model_with_effort(value: &str) -> ModelConfig {
        ModelConfig::new(ACP_CURRENT_MODEL).with_merged_request_params(HashMap::from([(
            THINKING_EFFORT_PARAM.to_string(),
            serde_json::json!(value),
        )]))
    }

    async fn expect_set_config_option(rx: &mut mpsc::Receiver<ClientRequest>) -> (String, String) {
        match rx.recv().await.expect("expected a SetConfigOption request") {
            ClientRequest::SetConfigOption {
                config_id,
                value,
                response_tx,
                ..
            } => {
                let _ = response_tx.send(Ok(()));
                (config_id, value)
            }
            _ => panic!("unexpected request kind"),
        }
    }

    async fn fail_set_config_option(
        rx: &mut mpsc::Receiver<ClientRequest>,
        error: agent_client_protocol::Error,
    ) {
        match rx.recv().await.expect("expected a SetConfigOption request") {
            ClientRequest::SetConfigOption { response_tx, .. } => {
                let _ = response_tx.send(Err(anyhow::Error::from(error)));
            }
            _ => panic!("unexpected request kind"),
        }
    }

    #[test]
    fn extract_effort_capability_reads_thought_level_option() {
        let options = vec![
            SessionConfigOption::select(
                "model",
                "Model",
                "sonnet",
                effort_select_options(&["sonnet"]),
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "effort",
                "Thinking",
                "high",
                effort_select_options(&["default", "low", "high", "xhigh"]),
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        ];

        let capability =
            extract_effort_capability(&options).expect("effort option should be found");

        assert_eq!(capability.option_id, "effort");
        assert_eq!(capability.current.as_deref(), Some("high"));
        assert_eq!(
            capability
                .values
                .iter()
                .map(|option| option.value.as_str())
                .collect::<Vec<_>>(),
            vec!["default", "low", "high", "xhigh"]
        );
    }

    #[test]
    fn extract_effort_capability_falls_back_to_effort_option_id() {
        let options = vec![SessionConfigOption::select(
            "effort",
            "Reasoning",
            "low",
            effort_select_options(&["low", "high"]),
        )];

        let capability =
            extract_effort_capability(&options).expect("effort option should be found");

        assert_eq!(capability.option_id, "effort");
        assert_eq!(capability.current.as_deref(), Some("low"));
    }

    #[test]
    fn extract_effort_capability_keeps_agent_labels() {
        let options = vec![SessionConfigOption::select(
            "effort",
            "Thinking",
            "default",
            vec![
                SessionConfigSelectOption::new("default", "Default"),
                SessionConfigSelectOption::new("xhigh", "Extra high"),
            ],
        )
        .category(SessionConfigOptionCategory::ThoughtLevel)];

        let capability =
            extract_effort_capability(&options).expect("effort option should be found");

        assert_eq!(
            capability
                .values
                .iter()
                .map(|option| (option.value.as_str(), option.label.as_str()))
                .collect::<Vec<_>>(),
            vec![("default", "Default"), ("xhigh", "Extra high")]
        );
    }

    #[test]
    fn extract_effort_capability_flattens_grouped_values() {
        let options = vec![SessionConfigOption::select(
            "effort",
            "Thinking",
            "medium",
            vec![
                SessionConfigSelectGroup::new(
                    "standard",
                    "Standard",
                    effort_select_options(&["low", "medium"]),
                ),
                SessionConfigSelectGroup::new(
                    "extended",
                    "Extended",
                    effort_select_options(&["high", "max"]),
                ),
            ],
        )
        .category(SessionConfigOptionCategory::ThoughtLevel)];

        let capability =
            extract_effort_capability(&options).expect("effort option should be found");

        assert_eq!(
            capability
                .values
                .iter()
                .map(|option| option.value.as_str())
                .collect::<Vec<_>>(),
            vec!["low", "medium", "high", "max"]
        );
    }

    #[test]
    fn extract_effort_capability_returns_none_without_effort_option() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "sonnet",
            effort_select_options(&["sonnet"]),
        )
        .category(SessionConfigOptionCategory::Model)];

        assert!(extract_effort_capability(&options).is_none());
    }

    #[test]
    fn config_option_update_replaces_effort_state() {
        let effort_state = Arc::new(Mutex::new(Some(effort_capability(&["low"], "low"))));
        let update = ConfigOptionUpdate::new(vec![SessionConfigOption::select(
            "effort",
            "Thinking",
            "xhigh",
            effort_select_options(&["default", "xhigh"]),
        )
        .category(SessionConfigOptionCategory::ThoughtLevel)]);

        refresh_effort_state(&effort_state, &update.config_options);

        let state = effort_state
            .lock()
            .unwrap()
            .clone()
            .expect("state replaced");
        assert_eq!(state.current.as_deref(), Some("xhigh"));
        assert_eq!(
            state
                .values
                .iter()
                .map(|option| option.value.as_str())
                .collect::<Vec<_>>(),
            vec!["default", "xhigh"]
        );
    }

    #[test]
    fn refresh_effort_state_clears_when_agent_drops_the_option() {
        let effort_state = Arc::new(Mutex::new(Some(effort_capability(&["low", "high"], "low"))));

        refresh_effort_state(
            &effort_state,
            &[SessionConfigOption::select(
                "model",
                "Model",
                "sonnet",
                effort_select_options(&["sonnet"]),
            )
            .category(SessionConfigOptionCategory::Model)],
        );

        assert!(effort_state.lock().unwrap().is_none());
    }

    #[test]
    fn publish_effort_state_notifies_subscribers() {
        let effort = AcpEffortState::new();
        let mut subscriber = effort.updates.subscribe();

        publish_effort_state(
            &effort,
            &[SessionConfigOption::select(
                "effort",
                "Thinking",
                "high",
                effort_select_options(&["default", "high"]),
            )
            .category(SessionConfigOptionCategory::ThoughtLevel)],
        );

        assert!(subscriber.has_changed().unwrap());
        assert_eq!(
            subscriber.borrow_and_update().clone(),
            ThinkingEffortSupport::Options(effort_capability(&["default", "high"], "high"))
        );
    }

    #[test]
    fn clearing_effort_state_allows_same_options_to_be_republished() {
        let effort = AcpEffortState::new();
        let mut subscriber = effort.updates.subscribe();
        let capability = effort_capability(&["default", "high"], "high");

        replace_effort_state(&effort, Some(capability.clone()));
        assert!(subscriber.has_changed().unwrap());
        subscriber.borrow_and_update();

        assert_eq!(
            replace_effort_state(&effort, None),
            Some(capability.clone())
        );
        assert!(subscriber.has_changed().unwrap());
        assert_eq!(
            subscriber.borrow_and_update().clone(),
            ThinkingEffortSupport::Unsupported
        );

        replace_effort_state(&effort, Some(capability.clone()));
        assert!(subscriber.has_changed().unwrap());
        assert_eq!(
            subscriber.borrow_and_update().clone(),
            ThinkingEffortSupport::Options(capability)
        );
    }

    #[test_case("high" => Some("high".to_string()) ; "exact match passes through")]
    #[test_case("HIGH" => Some("high".to_string()) ; "match ignores case")]
    #[test_case("off" => Some("default".to_string()) ; "off maps to the agent default")]
    #[test_case("max" => Some("xhigh".to_string()) ; "max maps to xhigh")]
    #[test_case("medium" => None ; "value the agent does not offer is not forwarded")]
    fn map_effort_value_maps_goose_values_onto_agent_values(value: &str) -> Option<String> {
        map_effort_value(
            &effort_capability(&["default", "low", "high", "xhigh"], "default"),
            value,
        )
    }

    #[test]
    fn map_effort_value_prefers_max_when_agent_offers_it() {
        let capability = effort_capability(&["default", "max", "xhigh"], "default");

        assert_eq!(
            map_effort_value(&capability, "max"),
            Some("max".to_string())
        );
        assert_eq!(
            map_effort_value(&capability, "xhigh"),
            Some("xhigh".to_string())
        );
    }

    #[test]
    fn thinking_effort_support_reports_agent_options() {
        let (tx, _rx) = mpsc::channel(1);
        let capability = effort_capability(&["default", "high"], "default");
        let provider = test_provider_with_effort(tx, Some(capability.clone()));

        assert_eq!(
            provider.thinking_effort_support(),
            ThinkingEffortSupport::Options(capability)
        );
    }

    #[test]
    fn thinking_effort_support_is_unsupported_without_an_effort_option() {
        let (provider, _) = test_provider();

        assert_eq!(
            provider.thinking_effort_support(),
            ThinkingEffortSupport::Unsupported
        );
    }

    #[tokio::test]
    async fn set_thinking_effort_forwards_the_pick_to_the_agent() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        let handle = tokio::spawn(async move {
            provider
                .set_thinking_effort("session", "high")
                .await
                .unwrap()
        });

        assert_eq!(
            expect_set_config_option(&mut rx).await,
            ("effort".to_string(), "high".to_string())
        );

        assert!(handle.await.unwrap());
    }

    #[tokio::test]
    async fn set_thinking_effort_is_applied_as_a_no_op_without_an_effort_option() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_effort(tx, None);

        assert!(provider
            .set_thinking_effort("session", "off")
            .await
            .unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn set_thinking_effort_rejects_non_off_value_without_an_effort_option() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_effort(tx, None);

        let result = provider.set_thinking_effort("session", "high").await;

        assert!(matches!(result, Err(ProviderError::InvalidValue(_))));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn set_thinking_effort_rejects_values_the_agent_does_not_offer() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        let result = provider.set_thinking_effort("session", "medium").await;

        assert!(matches!(result, Err(ProviderError::InvalidValue(_))));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn set_thinking_effort_reports_an_agent_value_rejection_as_invalid() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        let handle =
            tokio::spawn(async move { provider.set_thinking_effort("session", "high").await });
        fail_set_config_option(&mut rx, agent_client_protocol::Error::invalid_params()).await;

        assert!(matches!(
            handle.await.unwrap(),
            Err(ProviderError::InvalidValue(_))
        ));
    }

    /// A dead subprocess or dropped connection surfaces as `internal_error` from
    /// the client library, which says nothing about the value the client picked.
    #[tokio::test]
    async fn set_thinking_effort_reports_a_transport_failure_as_a_request_failure() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        let handle =
            tokio::spawn(async move { provider.set_thinking_effort("session", "high").await });
        fail_set_config_option(&mut rx, agent_client_protocol::Error::internal_error()).await;

        assert!(matches!(
            handle.await.unwrap(),
            Err(ProviderError::RequestFailed(_))
        ));
    }

    #[tokio::test]
    async fn set_thinking_effort_reports_a_dropped_response_as_a_request_failure() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        let handle =
            tokio::spawn(async move { provider.set_thinking_effort("session", "high").await });
        drop(rx.recv().await.expect("expected a SetConfigOption request"));

        assert!(matches!(
            handle.await.unwrap(),
            Err(ProviderError::RequestFailed(_))
        ));
    }

    #[tokio::test]
    async fn apply_effort_if_changed_forwards_the_persisted_value() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_effort(
            tx,
            Some(effort_capability(&["default", "low", "xhigh"], "default")),
        );
        let model = model_with_effort("max");

        let handle =
            tokio::spawn(async move { provider.apply_effort_if_changed(&model).await.unwrap() });

        assert_eq!(
            expect_set_config_option(&mut rx).await,
            ("effort".to_string(), "xhigh".to_string())
        );

        handle.await.unwrap();
    }

    #[tokio::test]
    async fn apply_effort_if_changed_skips_when_agent_already_has_the_value() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "high")));

        provider
            .apply_effort_if_changed(&model_with_effort("high"))
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
    }

    /// A refresh that reverts the agent's own effort (e.g. a model switch
    /// rebuilding per-model levels) must not be masked by a stale record of
    /// what goose last sent: the persisted value gets re-applied.
    #[tokio::test]
    async fn apply_effort_if_changed_resends_after_the_agent_resets_its_effort() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "high")));
        refresh_effort_state(
            &provider.effort.capability,
            &[SessionConfigOption::select(
                "effort",
                "Thinking",
                "default",
                effort_select_options(&["default", "high"]),
            )
            .category(SessionConfigOptionCategory::ThoughtLevel)],
        );

        let handle = tokio::spawn(async move {
            provider
                .apply_effort_if_changed(&model_with_effort("high"))
                .await
                .unwrap()
        });

        assert_eq!(
            expect_set_config_option(&mut rx).await,
            ("effort".to_string(), "high".to_string())
        );

        handle.await.unwrap();
    }

    /// The menu advertises the global default once the persisted pick stops
    /// being offered (a model switch rebuilt the agent's selector), so the send
    /// path has to apply it too — otherwise the agent silently runs at its own
    /// current while the client shows the global.
    #[tokio::test]
    async fn apply_effort_if_changed_falls_back_to_the_global_default() {
        let _guard = env_lock::lock_env([("GOOSE_THINKING_EFFORT", Some("high"))]);
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));
        let model = model_with_effort("medium");

        let handle =
            tokio::spawn(async move { provider.apply_effort_if_changed(&model).await.unwrap() });

        assert_eq!(
            expect_set_config_option(&mut rx).await,
            ("effort".to_string(), "high".to_string())
        );

        handle.await.unwrap();
    }

    #[tokio::test]
    async fn apply_effort_if_changed_skips_unmapped_value() {
        // Unoffered by the capability below, so the global default never wins
        // and the test doesn't depend on the machine's configured value.
        let _guard = env_lock::lock_env([("GOOSE_THINKING_EFFORT", Some("medium"))]);
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        provider
            .apply_effort_if_changed(&model_with_effort("medium"))
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn apply_effort_if_changed_skips_without_an_effort_option() {
        let (tx, mut rx) = mpsc::channel(1);
        let provider = test_provider_with_effort(tx, None);

        provider
            .apply_effort_if_changed(&model_with_effort("high"))
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn apply_effort_if_changed_skips_session_without_a_persisted_value() {
        let _guard = env_lock::lock_env([("GOOSE_THINKING_EFFORT", Some("medium"))]);
        let (tx, mut rx) = mpsc::channel(1);
        let provider =
            test_provider_with_effort(tx, Some(effort_capability(&["default", "high"], "default")));

        provider
            .apply_effort_if_changed(&ModelConfig::new(ACP_CURRENT_MODEL))
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
    }

    fn test_acp_config(
        mode_mapping: HashMap<GooseMode, Vec<String>>,
        session_mode_id: Option<String>,
    ) -> AcpProviderConfig {
        AcpProviderConfig {
            command: PathBuf::new(),
            args: vec![],
            env: vec![],
            env_remove: vec![],
            work_dir: PathBuf::new(),
            mcp_servers: vec![],
            session_mode_id,
            session_config_options: vec![],
            model_config_option_id: None,
            mode_mapping,
            llm_backend: None,
            spawn_backend: None,
            notification_callback: None,
            negotiate_terminal_output: false,
        }
    }

    #[tokio::test]
    async fn cancelling_start_stops_client_loop() {
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_in_loop = stopped.clone();
        let start = AcpProvider::start(
            "acp-test".to_string(),
            GooseMode::Auto,
            test_acp_config(HashMap::new(), None),
            None,
            Box::new(move |_, _, init_tx, cancel_rx| {
                Box::pin(async move {
                    let _init_tx = init_tx;
                    let _ = cancel_rx.await;
                    stopped_in_loop.store(true, Ordering::SeqCst);
                })
            }),
        );

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), start)
                .await
                .is_err()
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !stopped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// In-process ACP agent that records prompts, config options and cancels
    /// it receives.
    struct FakeAcpAgent {
        prompts: Arc<Mutex<Vec<String>>>,
        cancels: Arc<Mutex<u32>>,
        /// Config option values in the order the requests arrived, recorded
        /// before `config_option_gate` is awaited.
        config_options: Arc<Mutex<Vec<String>>>,
        /// When set, `session/set_config_option` waits on this gate instead of
        /// answering, mimicking a backend that hangs applying an option.
        config_option_gate: Option<Arc<tokio::sync::Notify>>,
    }

    impl agent_client_protocol::ConnectTo<Client> for FakeAcpAgent {
        async fn connect_to(
            self,
            client: impl agent_client_protocol::ConnectTo<Agent>,
        ) -> std::result::Result<(), agent_client_protocol::Error> {
            let prompts = self.prompts;
            let cancels = self.cancels;
            let config_options = self.config_options;
            let config_option_gate = self.config_option_gate;
            Agent
                .builder()
                .on_receive_request(
                    async move |req: SetSessionConfigOptionRequest, responder, cx| {
                        if let Some(value) = req.value.as_value_id() {
                            config_options.lock().unwrap().push(value.0.to_string());
                        }
                        // Mirror the real server, which applies config options
                        // in spawned tasks: dispatch keeps serving requests
                        // while one is still being applied.
                        let gate = config_option_gate.clone();
                        cx.spawn(async move {
                            if let Some(gate) = gate.as_ref() {
                                gate.notified().await;
                            }
                            responder.respond(
                                agent_client_protocol::schema::v1::SetSessionConfigOptionResponse::new(
                                    vec![],
                                ),
                            )?;
                            Ok(())
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: InitializeRequest, responder, _cx| {
                        responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest, responder, _cx| {
                        responder.respond(NewSessionResponse::new("fake-session"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let prompts = prompts.clone();
                        async move |req: PromptRequest, responder, _cx| {
                            let text = req
                                .prompt
                                .iter()
                                .filter_map(|block| match block {
                                    ContentBlock::Text(text) => Some(text.text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            prompts.lock().unwrap().push(text);
                            responder.respond(PromptResponse::new(StopReason::EndTurn))
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_notification(
                    {
                        let cancels = cancels.clone();
                        async move |_n: CancelNotification, _cx| {
                            *cancels.lock().unwrap() += 1;
                            Ok(())
                        }
                    },
                    agent_client_protocol::on_receive_notification!(),
                )
                .connect_to(client)
                .await
        }
    }

    async fn fake_connected_provider() -> (AcpProvider, Arc<Mutex<Vec<String>>>, Arc<Mutex<u32>>) {
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let cancels = Arc::new(Mutex::new(0));
        let provider = AcpProvider::connect_with_transport(
            "acp-test".to_string(),
            GooseMode::Auto,
            test_acp_config(HashMap::new(), None),
            FakeAcpAgent {
                prompts: prompts.clone(),
                cancels: cancels.clone(),
                config_options: Arc::new(Mutex::new(Vec::new())),
                config_option_gate: None,
            },
            None,
        )
        .await
        .unwrap();
        (provider, prompts, cancels)
    }

    /// An agent that advertises steering and holds each prompt open, the way
    /// claude-agent-acp holds a turn for live background subagents: it says
    /// "before", then waits for `resume`, says "after", and ends the turn.
    struct FakeSteeringAgent {
        outcome: &'static str,
        steers: Arc<Mutex<Vec<String>>>,
        resume: Arc<tokio::sync::Notify>,
    }

    impl agent_client_protocol::ConnectTo<Client> for FakeSteeringAgent {
        async fn connect_to(
            self,
            client: impl agent_client_protocol::ConnectTo<Agent>,
        ) -> std::result::Result<(), agent_client_protocol::Error> {
            let FakeSteeringAgent {
                outcome,
                steers,
                resume,
            } = self;
            let say = |cx: &ConnectionTo<Client>, text: &str| {
                cx.send_notification(SessionNotification::new(
                    "fake-session",
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(text),
                    ))),
                ))
            };
            Agent
                .builder()
                .on_receive_request(
                    async move |_req: InitializeRequest, responder, _cx| {
                        let mut meta = agent_client_protocol::schema::v1::Meta::new();
                        meta.insert(
                            "steering".to_string(),
                            serde_json::json!({ "supported": true }),
                        );
                        responder.respond(InitializeResponse::new(ProtocolVersion::V1).meta(meta))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: NewSessionRequest, responder, _cx| {
                        responder.respond(NewSessionResponse::new("fake-session"))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: PromptRequest, responder, cx| {
                        let resume = resume.clone();
                        cx.clone().spawn(async move {
                            say(&cx, "before")?;
                            resume.notified().await;
                            say(&cx, "after")?;
                            responder.respond(PromptResponse::new(StopReason::EndTurn))
                        })?;
                        Ok(())
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: SteeringRequest, responder, _cx| {
                        steers
                            .lock()
                            .unwrap()
                            .extend(req.prompt.iter().filter_map(|block| match block {
                                ContentBlock::Text(text) => Some(text.text.clone()),
                                _ => None,
                            }));
                        responder.respond(crate::acp::steering::SteeringResponse {
                            outcome: outcome.to_string(),
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(client)
                .await
        }
    }

    async fn fake_steering_provider(
        outcome: &'static str,
    ) -> (
        AcpProvider,
        Arc<Mutex<Vec<String>>>,
        Arc<tokio::sync::Notify>,
    ) {
        let steers = Arc::new(Mutex::new(Vec::new()));
        let resume = Arc::new(tokio::sync::Notify::new());
        let provider = AcpProvider::connect_with_transport(
            "acp-test".to_string(),
            GooseMode::Auto,
            test_acp_config(HashMap::new(), None),
            FakeSteeringAgent {
                outcome,
                steers: steers.clone(),
                resume: resume.clone(),
            },
            None,
        )
        .await
        .unwrap();
        (provider, steers, resume)
    }

    async fn next_message(stream: &mut MessageStream) -> Message {
        use futures::StreamExt;
        loop {
            let item = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .expect("the turn stalled")
                .expect("the turn ended early")
                .unwrap();
            if let (Some(message), _) = item {
                return message;
            }
        }
    }

    #[tokio::test]
    async fn a_steer_joins_the_held_turn_in_order() {
        use futures::StreamExt;

        let (provider, steers, resume) = fake_steering_provider("injected").await;
        let model = ModelConfig::new("some-model");
        let messages = vec![Message::user().with_text("start the subagent")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();

        let before = next_message(&mut stream).await;
        assert_eq!(before.as_concat_text(), "before");

        let steer = Message::user().with_text("stop merging").with_id("steer_1");
        assert!(provider.steer("goose-session", &steer).await);
        assert_eq!(*steers.lock().unwrap(), vec!["stop merging".to_string()]);
        resume.notify_one();

        let steered = next_message(&mut stream).await;
        assert_eq!(steered.role, Role::User);
        assert!(steered.metadata.steer);
        assert_eq!(steered.id.as_deref(), Some("steer_1"));
        assert_eq!(steered.as_concat_text(), "stop merging");

        let after = next_message(&mut stream).await;
        assert_eq!(after.as_concat_text(), "after");
        assert_ne!(
            after.id, before.id,
            "the reply to the steer must not join the bubble before it"
        );
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
    }

    #[tokio::test]
    async fn a_steer_the_agent_cannot_inject_is_left_to_goose() {
        use futures::StreamExt;

        let (provider, steers, resume) = fake_steering_provider("promptRequired").await;
        let steer = Message::user().with_text("stop merging");
        assert!(
            !provider.steer("goose-session", &steer).await,
            "with no prompt in flight there is no turn to steer"
        );
        assert!(steers.lock().unwrap().is_empty());

        let model = ModelConfig::new("some-model");
        let messages = vec![Message::user().with_text("start the subagent")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        next_message(&mut stream).await;
        assert!(!provider.steer("goose-session", &steer).await);
        resume.notify_one();

        let mut rest = Vec::new();
        while let Some(item) = stream.next().await {
            if let (Some(message), _) = item.unwrap() {
                rest.push(message);
            }
        }
        assert!(rest.iter().all(|message| !message.metadata.steer));
    }

    #[tokio::test]
    async fn an_agent_without_steering_is_never_asked() {
        let (provider, _prompts, _cancels) = fake_connected_provider().await;
        provider.active_prompt_epoch.store(1, Ordering::SeqCst);
        assert!(
            !provider
                .steer("goose-session", &Message::user().with_text("hi"))
                .await
        );
    }

    /// A cancel landing while the backend is still applying a pre-prompt
    /// config option must free the serial client loop: it stops awaiting the
    /// request instead of leaving later prompts queued behind a backend that
    /// may never answer.
    #[tokio::test]
    async fn cancel_during_pre_prompt_config_option_unblocks_the_client_loop() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut config = test_acp_config(HashMap::new(), None);
        config.model_config_option_id = Some("model".to_string());
        let provider = AcpProvider::connect_with_transport(
            "acp-test".to_string(),
            GooseMode::Auto,
            config,
            FakeAcpAgent {
                prompts: Arc::new(Mutex::new(Vec::new())),
                cancels: Arc::new(Mutex::new(0)),
                config_options: Arc::new(Mutex::new(Vec::new())),
                config_option_gate: Some(gate.clone()),
            },
            None,
        )
        .await
        .unwrap();
        let model = ModelConfig::new("some-model");
        let messages = vec![Message::user().with_text("hello")];

        // The reply stalls in apply_model_if_changed with the client loop
        // awaiting the backend. Cancelling it must end that await, which the
        // caller observes as the request failing rather than hanging.
        let scope = provider.begin_cancel_scope();
        let stalled = provider.stream(&model, "", &messages, &[]);
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            provider.cancel("goose-session", scope).await;
        };
        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(stalled, cancel),
        )
        .await;
        // Release the backend before asserting so a failure reports cleanly
        // instead of deadlocking the provider's drop on the client loop.
        gate.notify_one();

        let (result, ()) =
            joined.expect("client loop stayed blocked on the cancelled reply's config option");
        assert!(matches!(result, Err(ProviderError::RequestFailed(_))));
    }

    /// The abandoned request stays on the wire, so it can reach the backend
    /// after a later reply has applied a different model. Once it settles, the
    /// applied-model memo is dropped so the next reply re-applies its own
    /// model instead of leaving the backend on the abandoned one.
    #[tokio::test]
    async fn settled_abandoned_model_setup_invalidates_the_applied_model() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut config = test_acp_config(HashMap::new(), None);
        config.model_config_option_id = Some("model".to_string());
        let provider = AcpProvider::connect_with_transport(
            "acp-test".to_string(),
            GooseMode::Auto,
            config,
            FakeAcpAgent {
                prompts: Arc::new(Mutex::new(Vec::new())),
                cancels: Arc::new(Mutex::new(0)),
                config_options: Arc::new(Mutex::new(Vec::new())),
                config_option_gate: Some(gate.clone()),
            },
            None,
        )
        .await
        .unwrap();
        let model = ModelConfig::new("model-a");
        let messages = vec![Message::user().with_text("hello")];

        let scope = provider.begin_cancel_scope();
        let stalled = provider.stream(&model, "", &messages, &[]);
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            provider.cancel("goose-session", scope).await;
        };
        let (result, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(stalled, cancel),
        )
        .await
        .expect("client loop stayed blocked on the cancelled reply's config option");
        assert!(matches!(result, Err(ProviderError::RequestFailed(_))));

        // Stand in for a later reply having applied model B while the
        // abandoned model-a request was still outstanding.
        *provider.applied_model.lock().unwrap() = Some("model-b".to_string());

        gate.notify_one();

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while provider.applied_model.lock().unwrap().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a settled abandoned model setup must invalidate the applied model");
    }

    /// The abandoned setup can still be applied by the backend at any time, so
    /// a later reply must not select its model — or prompt — until that
    /// request has settled, or the backend could flip back under the prompt.
    #[tokio::test]
    async fn a_new_selection_waits_for_an_abandoned_model_setup_to_settle() {
        use futures::StreamExt;

        let gate = Arc::new(tokio::sync::Notify::new());
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let config_options = Arc::new(Mutex::new(Vec::new()));
        let mut config = test_acp_config(HashMap::new(), None);
        config.model_config_option_id = Some("model".to_string());
        let provider = AcpProvider::connect_with_transport(
            "acp-test".to_string(),
            GooseMode::Auto,
            config,
            FakeAcpAgent {
                prompts: prompts.clone(),
                cancels: Arc::new(Mutex::new(0)),
                config_options: config_options.clone(),
                config_option_gate: Some(gate.clone()),
            },
            None,
        )
        .await
        .unwrap();
        let messages = vec![Message::user().with_text("hello")];

        // Model A's setup is abandoned mid-request and stays on the wire.
        let model_a = ModelConfig::new("model-a");
        let model_b = ModelConfig::new("model-b");
        let scope = provider.begin_cancel_scope();
        let cancelled = provider.stream(&model_a, "", &messages, &[]);
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            provider.cancel("goose-session", scope).await;
        };
        let (result, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(cancelled, cancel),
        )
        .await
        .expect("client loop stayed blocked on the cancelled reply's config option");
        assert!(matches!(result, Err(ProviderError::RequestFailed(_))));

        // The next reply selects model B while A is still outstanding: it must
        // wait rather than prompt under a backend A could still flip.
        provider.begin_cancel_scope();
        let mut pending = Box::pin(provider.stream(&model_b, "", &messages, &[]));
        let proceeded_early = tokio::select! {
            _ = &mut pending => true,
            () = tokio::time::sleep(std::time::Duration::from_millis(300)) => false,
        };
        let selected_while_outstanding = config_options.lock().unwrap().clone();
        let prompted_while_outstanding = prompts.lock().unwrap().len();

        // Release the backend before asserting so a failure reports cleanly
        // instead of deadlocking the provider's drop on the client loop. The
        // abandoned request settles here, after which the new selection is
        // applied and its prompt goes out.
        let _releaser = tokio::spawn({
            let gate = gate.clone();
            async move {
                loop {
                    gate.notify_one();
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
        });
        if !proceeded_early {
            let mut stream = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
                .await
                .expect("the new selection never proceeded after the abandoned setup settled")
                .unwrap();
            while stream.next().await.is_some() {}
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert!(
            !proceeded_early,
            "model-b was applied before the abandoned setup settled"
        );
        assert_eq!(
            selected_while_outstanding.as_slice(),
            ["model-a"],
            "model-b must not be selected while the abandoned setup is outstanding"
        );
        assert_eq!(
            prompted_while_outstanding, 0,
            "no prompt may be sent while an abandoned model setup is outstanding"
        );
        assert_eq!(
            config_options.lock().unwrap().as_slice(),
            ["model-a", "model-b"],
            "the new selection must be applied after the abandoned setup settled"
        );
        assert_eq!(prompts.lock().unwrap().len(), 1);
    }

    /// A turn that keeps the backend's current model sends no selection of its
    /// own, so an abandoned setup landing mid-turn would decide the model it
    /// runs under. It has to wait for that request to settle just the same.
    #[tokio::test]
    async fn a_current_model_prompt_waits_for_an_abandoned_model_setup_to_settle() {
        use futures::StreamExt;

        let gate = Arc::new(tokio::sync::Notify::new());
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let mut config = test_acp_config(HashMap::new(), None);
        config.model_config_option_id = Some("model".to_string());
        let provider = AcpProvider::connect_with_transport(
            "acp-test".to_string(),
            GooseMode::Auto,
            config,
            FakeAcpAgent {
                prompts: prompts.clone(),
                cancels: Arc::new(Mutex::new(0)),
                config_options: Arc::new(Mutex::new(Vec::new())),
                config_option_gate: Some(gate.clone()),
            },
            None,
        )
        .await
        .unwrap();
        let messages = vec![Message::user().with_text("hello")];

        let scope = provider.begin_cancel_scope();
        let model_a = ModelConfig::new("model-a");
        let cancelled = provider.stream(&model_a, "", &messages, &[]);
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            provider.cancel("goose-session", scope).await;
        };
        let (result, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join(cancelled, cancel),
        )
        .await
        .expect("client loop stayed blocked on the cancelled reply's config option");
        assert!(matches!(result, Err(ProviderError::RequestFailed(_))));

        provider.begin_cancel_scope();
        let current = ModelConfig::new(ACP_CURRENT_MODEL);
        let mut pending = Box::pin(provider.stream(&current, "", &messages, &[]));
        let proceeded_early = tokio::select! {
            _ = &mut pending => true,
            () = tokio::time::sleep(std::time::Duration::from_millis(300)) => false,
        };
        let prompted_while_outstanding = prompts.lock().unwrap().len();

        // Release the backend before asserting so a failure reports cleanly
        // instead of deadlocking the provider's drop on the client loop.
        let _releaser = tokio::spawn({
            let gate = gate.clone();
            async move {
                loop {
                    gate.notify_one();
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
        });
        if !proceeded_early {
            let mut stream = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
                .await
                .expect("the current-model prompt never proceeded after the setup settled")
                .unwrap();
            while stream.next().await.is_some() {}
        }

        assert!(
            !proceeded_early,
            "a current-model prompt went out before the abandoned setup settled"
        );
        assert_eq!(
            prompted_while_outstanding, 0,
            "no prompt may be sent while an abandoned model setup is outstanding"
        );
        assert_eq!(prompts.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cancel_before_prompt_send_suppresses_prompt_until_new_scope() {
        use futures::StreamExt;

        let (provider, prompts, cancels) = fake_connected_provider().await;
        let model = ModelConfig::new("test-model");
        let messages = vec![Message::user().with_text("hello")];

        // Cancel fires before the prompt reaches the wire: with no active run
        // the backend would ignore a notification (and none is sent), so the
        // prompt must be suppressed instead of starting a turn nothing can
        // cancel.
        let scope = provider.begin_cancel_scope();
        provider.cancel("goose-session", scope).await;
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        assert!(stream.next().await.is_none());
        assert_eq!(
            prompts.lock().unwrap().len(),
            0,
            "prompt must not start after its only cancel already fired"
        );

        // A new reply opens a fresh scope, so prompting works again.
        provider.begin_cancel_scope();
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(
            prompts.lock().unwrap().len(),
            1,
            "prompt in a fresh cancel scope must reach the backend"
        );
        assert_eq!(
            *cancels.lock().unwrap(),
            0,
            "no session/cancel should reach the backend when nothing was in flight"
        );
    }

    #[tokio::test]
    async fn late_cancel_from_previous_reply_does_not_suppress_new_prompt() {
        use futures::StreamExt;

        let (provider, prompts, _cancels) = fake_connected_provider().await;
        let model = ModelConfig::new("test-model");
        let messages = vec![Message::user().with_text("hello")];

        // Reply N's forwarder fires only after reply N+1 already began: the
        // cancel must be attributed to reply N's scope, not the current one.
        let stale_scope = provider.begin_cancel_scope();
        provider.begin_cancel_scope();
        provider.cancel("goose-session", stale_scope).await;

        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(
            prompts.lock().unwrap().len(),
            1,
            "a stale cancel must not suppress the newer reply's prompt"
        );
    }

    #[tokio::test]
    async fn stale_cancel_notification_is_not_sent_while_newer_prompt_active() {
        use futures::StreamExt;

        let (provider, prompts, cancels) = fake_connected_provider().await;
        let model = ModelConfig::new("test-model");
        let messages = vec![Message::user().with_text("hello")];

        // Turn N's forwarder fires while turn N+1's prompt is the active run:
        // the latch records N, but no session/cancel may reach the backend.
        let stale_scope = provider.begin_cancel_scope();
        let fresh_scope = provider.begin_cancel_scope();
        provider
            .active_prompt_epoch
            .store(fresh_scope, Ordering::SeqCst);
        provider.cancel("goose-session", stale_scope).await;
        provider.active_prompt_epoch.store(0, Ordering::SeqCst);

        // Round-trip a prompt so any (wrongly) sent notification would have
        // been processed by the fake agent before the count is checked.
        provider.begin_cancel_scope();
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(prompts.lock().unwrap().len(), 1);
        assert_eq!(
            *cancels.lock().unwrap(),
            0,
            "a stale cancel must not cancel the newer reply's active run"
        );

        // A cancel matching the in-flight prompt's scope still notifies.
        let scope = provider.begin_cancel_scope();
        provider.active_prompt_epoch.store(scope, Ordering::SeqCst);
        provider.cancel("goose-session", scope).await;
        provider.active_prompt_epoch.store(0, Ordering::SeqCst);
        provider.begin_cancel_scope();
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(
            *cancels.lock().unwrap(),
            1,
            "a cancel for the active prompt's own scope must reach the backend"
        );
    }

    /// `session/cancel` is session-scoped, so cancelling a newer reply whose
    /// prompt is still queued behind an older in-flight one must not reach the
    /// backend: it would abort the older run. The latch alone covers the
    /// queued prompt.
    #[tokio::test]
    async fn cancelling_a_queued_reply_does_not_abort_the_active_prompt() {
        use futures::StreamExt;

        let (provider, prompts, cancels) = fake_connected_provider().await;
        let model = ModelConfig::new("test-model");
        let messages = vec![Message::user().with_text("hello")];

        // Turn N is the active run while turn N+1 is cancelled before its own
        // prompt reaches the wire.
        let active_scope = provider.begin_cancel_scope();
        let queued_scope = provider.begin_cancel_scope();
        provider
            .active_prompt_epoch
            .store(active_scope, Ordering::SeqCst);
        provider.cancel("goose-session", queued_scope).await;
        provider.active_prompt_epoch.store(0, Ordering::SeqCst);

        // Round-trip a prompt so any (wrongly) sent notification would have
        // been processed by the fake agent before the count is checked.
        provider.begin_cancel_scope();
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(prompts.lock().unwrap().len(), 1);
        assert_eq!(
            *cancels.lock().unwrap(),
            0,
            "cancelling a queued reply must not cancel the older active run"
        );
    }

    /// Two prompts can be queued before the client loop handles either, so the
    /// handoff memo must ride along with each rather than being baked into
    /// whichever was built first: the prompt that is actually sent carries it.
    #[tokio::test]
    async fn suppressed_first_prompt_rolls_back_handoff_claim() {
        // The handoff memo budget reads GOOSE_CONTEXT_LIMIT, so hold it unset
        // against tests that set it under the same lock.
        let _guard = env_lock::lock_env([("GOOSE_CONTEXT_LIMIT", None::<&str>)]);
        use futures::StreamExt;

        let (provider, prompts, _cancels) = fake_connected_provider().await;
        let model = ModelConfig::new("test-model");
        let messages = vec![
            Message::assistant().with_text("prior answer"),
            Message::user().with_text("current request"),
        ];

        // The first prompt claims the one-shot handoff context, but its
        // cancel fires before the client loop sends it: the backend never
        // sees the context, so the claim must be rolled back.
        let scope = provider.begin_cancel_scope();
        provider.cancel("goose-session", scope).await;
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        assert!(stream.next().await.is_none());
        assert_eq!(prompts.lock().unwrap().len(), 0);

        // The next reply's prompt must carry the handoff context.
        provider.begin_cancel_scope();
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        while stream.next().await.is_some() {}
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("Conversation context from goose"),
            "prompt after a suppressed first prompt must include the handoff memo, got: {}",
            prompts[0]
        );
    }

    #[tokio::test]
    async fn stale_queued_prompt_stays_cancelled_after_new_reply_starts() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![Message::user().with_text("hello")];

        // Reply N enqueues its prompt; the client loop has not handled it yet.
        let scope_n = provider.begin_cancel_scope();
        let _stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let stale_epoch = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { cancel_epoch, .. } => cancel_epoch,
            _ => panic!("expected ACP prompt request"),
        };

        // Reply N is cancelled, then reply N+1 begins.
        provider.cancel("goose-session", scope_n).await;
        provider.begin_cancel_scope();
        let _stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let fresh_epoch = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { cancel_epoch, .. } => cancel_epoch,
            _ => panic!("expected ACP prompt request"),
        };

        // The stale prompt must still be seen as cancelled by the client
        // loop, while the new reply's prompt must not be.
        assert!(
            scope_cancelled(&provider.cancelled_scopes, stale_epoch),
            "stale queued prompt must stay cancelled (stale={stale_epoch})"
        );
        assert!(
            !scope_cancelled(&provider.cancelled_scopes, fresh_epoch),
            "new reply's prompt must not be suppressed (fresh={fresh_epoch})"
        );
    }

    /// Prompts from different replies can sit in the client-loop queue at the
    /// same time, so cancelling a later reply must not suppress an earlier,
    /// still-live one — a high-water mark would sweep it up.
    #[tokio::test]
    async fn cancelling_a_later_reply_leaves_an_earlier_queued_prompt_live() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![Message::user().with_text("hello")];

        // Reply N's prompt is queued, then reply N+1 queues its own behind it.
        provider.begin_cancel_scope();
        let _stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let earlier_epoch = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { cancel_epoch, .. } => cancel_epoch,
            _ => panic!("expected ACP prompt request"),
        };
        let scope_n_plus_1 = provider.begin_cancel_scope();
        let _stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let later_epoch = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { cancel_epoch, .. } => cancel_epoch,
            _ => panic!("expected ACP prompt request"),
        };

        provider.cancel("goose-session", scope_n_plus_1).await;

        assert!(
            scope_cancelled(&provider.cancelled_scopes, later_epoch),
            "the cancelled reply's prompt must be suppressed (later={later_epoch})"
        );
        assert!(
            !scope_cancelled(&provider.cancelled_scopes, earlier_epoch),
            "an earlier reply that was not cancelled must still reach the backend (earlier={earlier_epoch})"
        );
    }

    #[test_case(GooseMode::Auto)]
    #[test_case(GooseMode::Approve)]
    #[test_case(GooseMode::SmartApprove)]
    fn initial_mode_candidates_empty_when_mode_negotiation_disabled(mode: GooseMode) {
        let config = test_acp_config(HashMap::new(), None);
        assert!(initial_mode_candidates(&config, Some(mode)).is_empty());
    }

    #[test]
    fn initial_mode_candidates_prefer_mapping_then_fallback() {
        let mapping = HashMap::from([(GooseMode::Auto, vec!["bypassPermissions".to_string()])]);
        let config = test_acp_config(mapping, Some("default".to_string()));

        assert_eq!(
            initial_mode_candidates(&config, Some(GooseMode::Auto)),
            vec!["bypassPermissions".to_string()]
        );
        assert_eq!(
            initial_mode_candidates(&config, Some(GooseMode::Approve)),
            vec!["default".to_string()]
        );
    }

    fn mode_state(current: &str, available: &[&str]) -> SessionModeState {
        SessionModeState::new(
            SessionModeId::new(current),
            available
                .iter()
                .map(|id| SessionMode::new(SessionModeId::new(*id), *id))
                .collect(),
        )
    }

    #[test_case(
        &["full-access", "agent-full-access"],
        &["read-only", "auto", "full-access"],
        Some("full-access")
        ; "zed era ids"
    )]
    #[test_case(
        &["full-access", "agent-full-access"],
        &["read-only", "agent", "agent-full-access"],
        Some("agent-full-access")
        ; "agentclientprotocol era ids"
    )]
    #[test_case(
        &["full-access", "agent-full-access"],
        &["something-else"],
        None
        ; "no candidate offered"
    )]
    fn select_mode_id_picks_first_offered_candidate(
        candidates: &[&str],
        available: &[&str],
        expected: Option<&str>,
    ) {
        let candidates: Vec<String> = candidates.iter().map(|s| s.to_string()).collect();
        let modes = mode_state(available[0], available);
        assert_eq!(
            select_mode_id(&candidates, Some(&modes)),
            expected.map(|s| s.to_string())
        );
    }

    #[test]
    fn select_mode_id_first_candidate_when_agent_has_no_modes() {
        let candidates = vec!["full-access".to_string(), "agent-full-access".to_string()];
        assert_eq!(
            select_mode_id(&candidates, None),
            Some("full-access".to_string())
        );
    }

    #[tokio::test]
    async fn update_mode_without_mapping_skips_acp_request_but_tracks_mode() {
        let (tx, mut rx) = mpsc::channel(1);
        let (provider, _) = test_provider_with_tx(Some(tx));

        provider
            .update_mode("session", GooseMode::Approve)
            .await
            .unwrap();

        assert!(rx.try_recv().is_err());
        assert_eq!(*provider.goose_mode.lock().unwrap(), GooseMode::Approve);
    }

    #[tokio::test]
    async fn update_mode_with_mapping_sends_set_mode() {
        let (tx, mut rx) = mpsc::channel(1);
        let (mut provider, _) = test_provider_with_tx(Some(tx));
        provider.mode_mapping = HashMap::from([(GooseMode::Approve, vec!["plan".to_string()])]);

        let handle = tokio::spawn(async move {
            provider
                .update_mode("session", GooseMode::Approve)
                .await
                .unwrap();
            provider
        });

        match rx.recv().await.expect("expected a SetMode request") {
            ClientRequest::SetMode {
                mode_id,
                response_tx,
                ..
            } => {
                assert_eq!(mode_id, "plan");
                let _ = response_tx.send(Ok(()));
            }
            _ => panic!("unexpected request kind"),
        }

        let provider = handle.await.unwrap();
        assert_eq!(*provider.goose_mode.lock().unwrap(), GooseMode::Approve);
    }

    #[tokio::test]
    async fn update_mode_sends_candidate_offered_by_agent() {
        let (tx, mut rx) = mpsc::channel(1);
        let (mut provider, _) = test_provider_with_tx(Some(tx));
        provider.mode_mapping = HashMap::from([(
            GooseMode::Auto,
            vec!["full-access".to_string(), "agent-full-access".to_string()],
        )]);
        provider.session.lock().unwrap().response = NewSessionResponse::new("test-session").modes(
            mode_state("read-only", &["read-only", "agent", "agent-full-access"]),
        );

        let handle = tokio::spawn(async move {
            provider
                .update_mode("session", GooseMode::Auto)
                .await
                .unwrap();
            provider
        });

        match rx.recv().await.expect("expected a SetMode request") {
            ClientRequest::SetMode {
                mode_id,
                response_tx,
                ..
            } => {
                assert_eq!(mode_id, "agent-full-access");
                let _ = response_tx.send(Ok(()));
            }
            _ => panic!("unexpected request kind"),
        }

        let provider = handle.await.unwrap();
        assert_eq!(*provider.goose_mode.lock().unwrap(), GooseMode::Auto);
    }

    #[tokio::test]
    async fn update_mode_errors_when_no_candidate_offered() {
        let (tx, mut rx) = mpsc::channel(1);
        let (mut provider, _) = test_provider_with_tx(Some(tx));
        provider.mode_mapping =
            HashMap::from([(GooseMode::Approve, vec!["read-only".to_string()])]);
        provider.session.lock().unwrap().response = NewSessionResponse::new("test-session")
            .modes(mode_state("agent", &["agent", "agent-full-access"]));

        let result = provider.update_mode("session", GooseMode::Approve).await;

        assert!(result.is_err());
        assert!(rx.try_recv().is_err());
        assert_eq!(*provider.goose_mode.lock().unwrap(), GooseMode::Auto);
    }

    #[tokio::test]
    async fn reset_context_opens_a_fresh_session_and_closes_the_old_one() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, _) = test_provider_with_tx(Some(tx));
        provider.handoff_context_sent.store(true, Ordering::Release);
        provider.context_size.store(120_000, Ordering::Relaxed);
        *provider.applied_model.lock().unwrap() = Some("stale-model".to_string());

        let handle = tokio::spawn(async move {
            provider.reset_context().await.unwrap();
            provider
        });

        match rx.recv().await.expect("expected a NewSession request") {
            ClientRequest::NewSession { response_tx } => {
                let _ = response_tx.send(Ok(NewSessionResponse::new("fresh-session")));
            }
            _ => panic!("unexpected request kind"),
        }
        match rx.recv().await.expect("expected a CloseSession request") {
            ClientRequest::CloseSession { session_id } => {
                assert_eq!(session_id, SessionId::new("test-session"));
            }
            _ => panic!("unexpected request kind"),
        }

        let provider = handle.await.unwrap();
        assert_eq!(provider.acp_session_id(), SessionId::new("fresh-session"));
        assert!(!provider.handoff_context_sent.load(Ordering::Acquire));
        assert_eq!(provider.context_size.load(Ordering::Relaxed), 0);
        assert!(provider.applied_model.lock().unwrap().is_none());
        assert!(
            rx.try_recv().is_err(),
            "session setup (mode, config options) belongs to the client loop; reset_context must send nothing beyond the swap"
        );
    }

    fn acp_reply(text: &str, provider_session_id: &str, message_id: Option<&str>) -> Message {
        Message::assistant()
            .with_text(text)
            .with_inference(InferenceMetadata {
                provider: "acp-test".to_string(),
                requested_model: "model".to_string(),
                resolved_model: None,
                provider_session_id: Some(provider_session_id.to_string()),
            })
            .with_provider_message_id(message_id.map(str::to_string))
    }

    #[tokio::test]
    async fn stream_records_the_agent_message_id_on_each_chunk() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));

        let messages = vec![Message::user().with_text("hello")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();

        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };
        for update in [
            AcpUpdate::Thought("thinking".to_string(), Some("msg_a".to_string())),
            AcpUpdate::Text(TextContent::new("reply"), Some("msg_a".to_string())),
            AcpUpdate::Complete(StopReason::EndTurn, None),
        ] {
            response_tx.send(update).await.unwrap();
        }
        drop(response_tx);

        let mut ids = Vec::new();
        while let Some(item) = stream.next().await {
            if let (Some(message), _) = item.unwrap() {
                ids.push(message.metadata.provider_message_id);
            }
        }
        assert_eq!(
            ids,
            vec![Some("msg_a".to_string()), Some("msg_a".to_string())]
        );
    }

    fn two_replies_around_a_subagent_call() -> Vec<AcpUpdate> {
        let text =
            |text: &str, id: &str| AcpUpdate::Text(TextContent::new(text), Some(id.to_string()));
        vec![
            text("waiting ", "msg_a"),
            text("on you", "msg_a"),
            AcpUpdate::ToolCallStart {
                id: "sub-call".to_string(),
                name: "git push".to_string(),
                kind: ToolKind::Execute,
                raw_input: None,
                parent_tool_call_id: Some("toolu_agent".to_string()),
            },
            text(" still", "msg_a"),
            text("the PR is open", "msg_b"),
        ]
    }

    fn assert_second_reply_is_its_own_message(messages: &[Message]) {
        let ids: Vec<&Option<String>> = messages
            .iter()
            .filter(|m| !m.as_concat_text().is_empty())
            .map(|m| &m.id)
            .collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], ids[1]);
        assert_eq!(ids[1], ids[2], "a subagent call must not split a reply");
        assert_ne!(ids[2], ids[3], "a second reply must not join the first");
    }

    #[tokio::test]
    async fn a_second_reply_after_subagent_work_starts_its_own_message() {
        use futures::StreamExt;

        let (tx, mut rx) = mpsc::channel(1);
        let (provider, model) = test_provider_with_tx(Some(tx));
        let messages = vec![Message::user().with_text("hello")];
        let mut stream = provider.stream(&model, "", &messages, &[]).await.unwrap();
        let response_tx = match rx.recv().await.expect("expected ACP prompt request") {
            ClientRequest::Prompt { response_tx, .. } => response_tx,
            _ => panic!("expected ACP prompt request"),
        };
        for update in two_replies_around_a_subagent_call() {
            response_tx.send(update).await.unwrap();
        }
        response_tx
            .send(AcpUpdate::Complete(StopReason::EndTurn, None))
            .await
            .unwrap();

        let mut yielded = Vec::new();
        while let Some(item) = stream.next().await {
            if let (Some(message), _) = item.unwrap() {
                yielded.push(message);
            }
        }
        assert_second_reply_is_its_own_message(&yielded);
    }

    #[test]
    fn a_second_out_of_band_reply_after_subagent_work_starts_its_own_message() {
        let publisher = OutOfBandMessagePublisher::default();
        let published = collect_published(&publisher);
        for update in two_replies_around_a_subagent_call() {
            publisher.publish(update);
        }
        assert_second_reply_is_its_own_message(&published.lock().unwrap());
    }

    #[tokio::test]
    async fn truncate_context_forks_the_agent_session_at_the_last_kept_reply() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, _) = test_provider_with_tx(Some(tx));
        *provider.applied_model.lock().unwrap() = Some("stale-model".to_string());
        let kept = vec![
            Message::user().with_text("first"),
            acp_reply("first reply", "old-session", Some("msg_1")),
            Message::user().with_text("second"),
            acp_reply("second reply", "old-session", Some("msg_2")),
            acp_reply("unrecorded tail", "old-session", None),
        ];

        let handle = tokio::spawn(async move {
            provider.truncate_context(&kept).await.unwrap();
            provider
        });

        match rx.recv().await.expect("expected a ForkSession request") {
            ClientRequest::ForkSession {
                session_id,
                message_id,
                response_tx,
            } => {
                assert_eq!(session_id, SessionId::new("old-session"));
                assert_eq!(message_id, "msg_2");
                let _ = response_tx.send(Ok(NewSessionResponse::new("forked-session")));
            }
            _ => panic!("unexpected request kind"),
        }
        match rx.recv().await.expect("expected a CloseSession request") {
            ClientRequest::CloseSession { session_id } => {
                assert_eq!(session_id, SessionId::new("test-session"));
            }
            _ => panic!("unexpected request kind"),
        }

        let provider = handle.await.unwrap();
        assert_eq!(provider.acp_session_id(), SessionId::new("forked-session"));
        assert!(
            provider.handoff_context_sent.load(Ordering::Acquire),
            "the fork already holds the kept history, so no handoff memo may repeat it"
        );
        assert!(provider.applied_model.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn truncate_context_starts_fresh_when_no_kept_reply_names_a_fork_point() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, _) = test_provider_with_tx(Some(tx));
        provider.handoff_context_sent.store(true, Ordering::Release);
        let kept = vec![
            Message::user().with_text("first"),
            acp_reply("reply saved before ids were recorded", "old-session", None),
        ];

        let handle = tokio::spawn(async move {
            provider.truncate_context(&kept).await.unwrap();
            provider
        });

        match rx.recv().await.expect("expected a NewSession request") {
            ClientRequest::NewSession { response_tx } => {
                let _ = response_tx.send(Ok(NewSessionResponse::new("fresh-session")));
            }
            _ => panic!("unexpected request kind"),
        }
        assert!(matches!(
            rx.recv().await,
            Some(ClientRequest::CloseSession { .. })
        ));

        let provider = handle.await.unwrap();
        assert_eq!(provider.acp_session_id(), SessionId::new("fresh-session"));
        assert!(
            !provider.handoff_context_sent.load(Ordering::Acquire),
            "the fresh session needs the kept history as a handoff memo"
        );
    }

    #[tokio::test]
    async fn truncate_context_starts_fresh_when_the_fork_fails() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, _) = test_provider_with_tx(Some(tx));
        let kept = vec![
            Message::user().with_text("first"),
            acp_reply("first reply", "old-session", Some("msg_1")),
        ];

        let handle = tokio::spawn(async move {
            provider.truncate_context(&kept).await.unwrap();
            provider
        });

        match rx.recv().await.expect("expected a ForkSession request") {
            ClientRequest::ForkSession { response_tx, .. } => {
                let _ = response_tx.send(Err(anyhow::anyhow!("fork point not found")));
            }
            _ => panic!("unexpected request kind"),
        }
        match rx.recv().await.expect("expected a NewSession request") {
            ClientRequest::NewSession { response_tx } => {
                let _ = response_tx.send(Ok(NewSessionResponse::new("fresh-session")));
            }
            _ => panic!("unexpected request kind"),
        }
        assert!(matches!(
            rx.recv().await,
            Some(ClientRequest::CloseSession { .. })
        ));

        let provider = handle.await.unwrap();
        assert_eq!(provider.acp_session_id(), SessionId::new("fresh-session"));
    }

    fn mode_config_option_session() -> NewSessionResponse {
        NewSessionResponse::new("fresh-session").config_options(vec![SessionConfigOption::select(
            "mode",
            "Mode",
            "read-only",
            vec![
                SessionConfigSelectOption::new("read-only", "Read only"),
                SessionConfigSelectOption::new("full-access", "Full access"),
            ],
        )
        .category(SessionConfigOptionCategory::Mode)])
    }

    #[test]
    fn a_new_session_sends_the_mode_to_a_config_option_agent() {
        let session = mode_config_option_session();
        let action = initial_session_mode(&session, &["full-access".to_string()]).unwrap();
        assert_eq!(
            action,
            InitialSessionMode::ConfigOption("full-access".to_string())
        );
    }

    #[test]
    fn a_config_option_agent_is_preferred_over_session_modes() {
        let session = mode_config_option_session()
            .modes(mode_state("read-only", &["read-only", "full-access"]));
        let action = initial_session_mode(&session, &["full-access".to_string()]).unwrap();
        assert_eq!(
            action,
            InitialSessionMode::ConfigOption("full-access".to_string())
        );
    }

    #[test]
    fn an_agent_without_mode_surfaces_is_not_sent_a_mode() {
        let session = NewSessionResponse::new("fresh-session");
        let action = initial_session_mode(&session, &["full-access".to_string()]).unwrap();
        assert_eq!(action, InitialSessionMode::Unchanged);
    }

    #[test]
    fn a_session_modes_agent_gets_set_mode_only_when_it_differs() {
        let session = NewSessionResponse::new("fresh-session")
            .modes(mode_state("read-only", &["read-only", "agent"]));
        let action = initial_session_mode(&session, &["agent".to_string()]).unwrap();
        assert_eq!(action, InitialSessionMode::Mode("agent".to_string()));

        let session = NewSessionResponse::new("fresh-session")
            .modes(mode_state("agent", &["read-only", "agent"]));
        let action = initial_session_mode(&session, &["agent".to_string()]).unwrap();
        assert_eq!(action, InitialSessionMode::Unchanged);
    }

    #[test]
    fn a_session_modes_agent_offering_no_candidate_fails_setup() {
        let session = NewSessionResponse::new("fresh-session")
            .modes(mode_state("agent", &["agent", "agent-full-access"]));
        let result = initial_session_mode(&session, &["read-only".to_string()]);
        assert!(result.is_err());
    }

    #[test]
    fn updates_for_a_superseded_session_are_ignored() {
        let active = Arc::new(Mutex::new(None));
        assert!(
            is_active_session(&active, &SessionId::new("anything")),
            "updates arriving before a session exists cannot be attributed"
        );

        *active.lock().unwrap() = Some(SessionId::new("fresh-session"));
        assert!(is_active_session(&active, &SessionId::new("fresh-session")));
        assert!(!is_active_session(&active, &SessionId::new("old-session")));
    }

    #[test]
    fn a_loaded_session_becomes_the_one_updates_are_accepted_for() {
        let active = Arc::new(Mutex::new(Some(SessionId::new("replaced-session"))));

        latch_active_session(&active, &Ok(NewSessionResponse::new("resumed-session")));

        assert!(
            is_active_session(&active, &SessionId::new("resumed-session")),
            "a resumed session's updates must reach the turn, not be dropped as superseded"
        );
        assert!(!is_active_session(
            &active,
            &SessionId::new("replaced-session")
        ));
    }

    #[test]
    fn a_session_that_failed_setup_does_not_take_over_the_filter() {
        let active = Arc::new(Mutex::new(Some(SessionId::new("live-session"))));

        latch_active_session(&active, &Err(anyhow::anyhow!("session/load failed")));

        assert!(is_active_session(&active, &SessionId::new("live-session")));
    }

    #[tokio::test]
    async fn reset_context_leaves_the_session_in_place_when_the_agent_refuses() {
        let (tx, mut rx) = mpsc::channel(4);
        let (provider, _) = test_provider_with_tx(Some(tx));

        let handle = tokio::spawn(async move {
            let result = provider.reset_context().await;
            (provider, result)
        });

        match rx.recv().await.expect("expected a NewSession request") {
            ClientRequest::NewSession { response_tx } => {
                let _ = response_tx.send(Err(anyhow::anyhow!("agent said no")));
            }
            _ => panic!("unexpected request kind"),
        }

        let (provider, result) = handle.await.unwrap();
        assert!(result.is_err());
        assert_eq!(provider.acp_session_id(), SessionId::new("test-session"));
        assert!(rx.try_recv().is_err(), "the old session must not be closed");
    }

    #[tokio::test]
    async fn messages_to_prompt_includes_all_prior_handoff_context() {
        let messages = vec![
            Message::user().with_text("older context that should be retained"),
            Message::assistant().with_text("middle context"),
            Message::assistant().with_text("recent context"),
            Message::user().with_text("current request"),
        ];

        let blocks = prompt_with_handoff(&messages).await;

        assert_eq!(blocks.len(), 2);
        let memo = prompt_text(&blocks[0]);
        assert!(memo.contains("[user]: older context that should be retained"));
        assert!(memo.contains("[assistant]: middle context"));
        assert!(memo.contains("[assistant]: recent context"));
        assert_eq!(prompt_text(&blocks[1]), "current request");
    }

    #[test_case(
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::Stdio {
            name: "github".into(),
            description: String::new(),
            cmd: "/path/to/github-mcp-server".into(),
            args: vec!["stdio".into()],
            envs: Envs::new([("GITHUB_PERSONAL_ACCESS_TOKEN".into(), "ghp_xxxxxxxxxxxx".into())].into()),
            env_keys: vec![],
            timeout: None,
            cwd: None,
            bundled: Some(false),
            available_tools: vec![],
        }),
        vec![
            McpServer::Stdio(
                McpServerStdio::new("github", "/path/to/github-mcp-server")
                    .args(vec!["stdio".into()])
                    .env(vec![EnvVariable::new("GITHUB_PERSONAL_ACCESS_TOKEN", "ghp_xxxxxxxxxxxx")])
            )
        ]
        ; "stdio_converts_to_mcpserver_stdio"
    )]
    #[test_case(
        ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
            name: "github".into(),
            description: String::new(),
            uri: "https://api.githubcopilot.com/mcp/".into(),
            envs: Envs::default(),
            env_keys: vec![],
            headers: HashMap::from([("Authorization".into(), "Bearer ghp_xxxxxxxxxxxx".into())]),
            timeout: None,
            socket: None,
            client_id: None,
            client_secret_key: None,
            scopes: vec![],
            bundled: Some(false),
            available_tools: vec![],
        }),
        vec![
            McpServer::Http(
                McpServerHttp::new("github", "https://api.githubcopilot.com/mcp/")
                    .headers(vec![HttpHeader::new("Authorization", "Bearer ghp_xxxxxxxxxxxx")])
            )
        ]
        ; "streamable_http_converts_to_mcpserver_http_when_capable"
    )]
    fn test_extension_configs_to_mcp_servers(config: ExtensionConfig, expected: Vec<McpServer>) {
        let result = extension_configs_to_mcp_servers(&[config]);
        assert_eq!(result.len(), expected.len(), "server count mismatch");
        for (a, e) in result.iter().zip(expected.iter()) {
            match (a, e) {
                (McpServer::Stdio(actual), McpServer::Stdio(expected)) => {
                    assert_eq!(actual.name, expected.name);
                    assert_eq!(actual.command, expected.command);
                    assert_eq!(actual.args, expected.args);
                    assert_eq!(actual.env.len(), expected.env.len());
                }
                (McpServer::Http(actual), McpServer::Http(expected)) => {
                    assert_eq!(actual.name, expected.name);
                    assert_eq!(actual.url, expected.url);
                    assert_eq!(actual.headers.len(), expected.headers.len());
                }
                _ => panic!("server type mismatch"),
            }
        }
    }

    #[test]
    fn socket_backed_http_is_omitted_without_dropping_ordinary_http() {
        let socket_backed =
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
                name: "socket-backed".into(),
                description: String::new(),
                uri: "http://127.0.0.1:4711/mcp".into(),
                envs: Envs::default(),
                env_keys: vec![],
                headers: HashMap::from([("Authorization".into(), "Bearer socket-secret".into())]),
                timeout: None,
                socket: Some("/run/private-mcp.sock".into()),
                client_id: None,
                client_secret_key: None,
                scopes: vec![],
                bundled: Some(false),
                available_tools: vec![],
            });
        let ordinary_http =
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
                name: "ordinary-http".into(),
                description: String::new(),
                uri: "https://mcp.example.com/".into(),
                envs: Envs::default(),
                env_keys: vec![],
                headers: HashMap::from([("Authorization".into(), "Bearer network-secret".into())]),
                timeout: None,
                socket: None,
                client_id: None,
                client_secret_key: None,
                scopes: vec![],
                bundled: Some(false),
                available_tools: vec![],
            });

        let result = extension_configs_to_mcp_servers(&[socket_backed, ordinary_http]);

        assert_eq!(
            result,
            vec![McpServer::Http(
                McpServerHttp::new("ordinary-http", "https://mcp.example.com/").headers(vec![
                    HttpHeader::new("Authorization", "Bearer network-secret")
                ])
            )]
        );
    }

    #[test]
    fn test_filter_supported_servers_skips_http_without_capability() {
        let config =
            ExtensionConfig::External(oi_kit_agent::extension::ExtensionConfig::StreamableHttp {
                name: "github".into(),
                description: String::new(),
                uri: "https://api.githubcopilot.com/mcp/".into(),
                envs: Envs::default(),
                env_keys: vec![],
                headers: HashMap::from([(
                    "Authorization".into(),
                    "Bearer ghp_xxxxxxxxxxxx".into(),
                )]),
                timeout: None,
                socket: None,
                client_id: None,
                client_secret_key: None,
                scopes: vec![],
                bundled: Some(false),
                available_tools: vec![],
            });

        let servers = extension_configs_to_mcp_servers(&[config]);
        let filtered = filter_supported_servers(&servers, &McpCapabilities::default());
        assert!(filtered.is_empty());
    }

    #[test_case(GooseMode::Auto => Some(PermissionDecision::AllowOnce) ; "auto allows")]
    #[test_case(GooseMode::Approve => None ; "approve defers")]
    #[test_case(GooseMode::SmartApprove => None ; "smart_approve defers")]
    fn test_permission_decision_from_mode(mode: GooseMode) -> Option<PermissionDecision> {
        permission_decision_from_mode(mode)
    }

    #[test_case(
        HashMap::from([
            (GooseMode::Auto, vec!["yolo".to_string()]),
            (GooseMode::Approve, vec!["default".to_string()]),
            (GooseMode::SmartApprove, vec!["auto_edit".to_string()]),
        ]),
        HashMap::from([
            ("yolo".to_string(), vec![GooseMode::Auto]),
            ("default".to_string(), vec![GooseMode::Approve]),
            ("auto_edit".to_string(), vec![GooseMode::SmartApprove]),
        ])
        ; "gemini provider mapping"
    )]
    #[test_case(
        HashMap::from([
            (GooseMode::Auto, vec!["bypassPermissions".to_string()]),
            (GooseMode::Approve, vec!["default".to_string()]),
            (GooseMode::SmartApprove, vec!["acceptEdits".to_string()]),
        ]),
        HashMap::from([
            ("bypassPermissions".to_string(), vec![GooseMode::Auto]),
            ("default".to_string(), vec![GooseMode::Approve]),
            ("acceptEdits".to_string(), vec![GooseMode::SmartApprove]),
        ])
        ; "claude provider mapping"
    )]
    #[test_case(
        HashMap::from([
            (GooseMode::Auto, vec!["full-access".to_string(), "agent-full-access".to_string()]),
            (GooseMode::Approve, vec!["read-only".to_string()]),
            (GooseMode::SmartApprove, vec!["auto".to_string(), "agent".to_string()]),
        ]),
        HashMap::from([
            ("full-access".to_string(), vec![GooseMode::Auto]),
            ("agent-full-access".to_string(), vec![GooseMode::Auto]),
            ("read-only".to_string(), vec![GooseMode::Approve]),
            ("auto".to_string(), vec![GooseMode::SmartApprove]),
            ("agent".to_string(), vec![GooseMode::SmartApprove]),
        ])
        ; "codex candidates for both bridge generations"
    )]
    fn test_reverse_mode_mapping(
        forward: HashMap<GooseMode, Vec<String>>,
        expected: HashMap<String, Vec<GooseMode>>,
    ) {
        let result = reverse_mode_mapping(&forward);
        assert_eq!(result.len(), expected.len());
        for (key, expected_modes) in &expected {
            let actual = result.get(key).expect("missing key");
            assert_eq!(
                actual.len(),
                expected_modes.len(),
                "length mismatch for key {key}"
            );
            for mode in expected_modes {
                assert!(actual.contains(mode), "missing {mode:?} for key {key}");
            }
        }
    }

    #[test_case(
        NewSessionResponse::new("s1")
            .config_options(vec![
                SessionConfigOption::select("model", "Model", "default", vec![
                    SessionConfigSelectOption::new("default", "Default (recommended)"),
                    SessionConfigSelectOption::new("sonnet", "Sonnet"),
                    SessionConfigSelectOption::new("haiku", "Haiku"),
                ])
                .category(SessionConfigOptionCategory::Model),
            ])
        => Ok(("default".to_string(), vec!["default".to_string(), "sonnet".to_string(), "haiku".to_string()]))
        ; "model is resolved from config_options"
    )]
    #[test_case(
        NewSessionResponse::new("s1")
            .config_options(vec![
                SessionConfigOption::select("model", "Model", "auto-gemini-3", vec![
                    SessionConfigSelectOption::new("auto-gemini-3", "Auto (Gemini 3)"),
                    SessionConfigSelectOption::new("auto-gemini-2.5", "Auto (Gemini 2.5)"),
                    SessionConfigSelectOption::new("gemini-2.5-pro", "gemini-2.5-pro"),
                ])
                .category(SessionConfigOptionCategory::Model),
            ])
        => Ok(("auto-gemini-3".to_string(), vec!["auto-gemini-3".to_string(), "auto-gemini-2.5".to_string(), "gemini-2.5-pro".to_string()]))
        ; "model with multiple options"
    )]
    #[test_case(
        NewSessionResponse::new("s1")
        => Err(ProviderError::RequestFailed(
            "test: agent returned no model config_options".to_string()
        ))
        ; "missing model config_options is an error"
    )]
    fn test_resolve_model_info(
        response: NewSessionResponse,
    ) -> Result<(String, Vec<String>), ProviderError> {
        resolve_model_info("test", &response)
    }

    fn duplicate_read_only_reverse_modes() -> HashMap<String, Vec<GooseMode>> {
        HashMap::from([
            ("full-access".to_string(), vec![GooseMode::Auto]),
            (
                "read-only".to_string(),
                vec![GooseMode::Approve, GooseMode::SmartApprove],
            ),
            ("auto".to_string(), vec![GooseMode::SmartApprove]),
        ])
    }

    #[test_case(
        "full-access", GooseMode::Auto, Some(GooseMode::Auto)
        ; "unique mapping returns the only candidate"
    )]
    #[test_case(
        "read-only", GooseMode::Approve, Some(GooseMode::Approve)
        ; "duplicate prefers current when current is Approve"
    )]
    #[test_case(
        "read-only", GooseMode::SmartApprove, Some(GooseMode::SmartApprove)
        ; "duplicate prefers current when current is SmartApprove"
    )]
    #[test_case(
        "read-only", GooseMode::Auto, Some(GooseMode::Approve)
        ; "duplicate falls back to first when current not in candidates"
    )]
    #[test_case(
        "unknown-id", GooseMode::Auto, None
        ; "unknown mode id returns None"
    )]
    fn test_resolve_mode(mode_id: &str, current: GooseMode, expected: Option<GooseMode>) {
        let reverse_modes = duplicate_read_only_reverse_modes();
        let current = Arc::new(Mutex::new(current));
        let result = resolve_mode(&reverse_modes, mode_id, &current);
        if mode_id == "read-only" && expected == Some(GooseMode::Approve) {
            assert!(result == Some(GooseMode::Approve) || result == Some(GooseMode::SmartApprove));
        } else {
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn terminal_output_becomes_the_console_block_of_a_plain_client() {
        let accumulated = AccumulatedToolCall {
            terminal_output: "hello from shell\n".to_string(),
            content: vec![ToolCallContent::Terminal(
                agent_client_protocol::schema::v1::Terminal::new(
                    agent_client_protocol::schema::v1::TerminalId::new("toolu_1"),
                ),
            )],
            ..Default::default()
        };

        let (raw_output, content, _) = accumulated.into_result_parts();
        let out = acp_tool_call_content_to_rmcp(content, raw_output);

        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].as_text().map(|text| text.text.as_str()),
            Some("```console\nhello from shell\n```")
        );
    }

    #[test]
    fn a_command_with_no_output_has_no_result_text() {
        let accumulated = AccumulatedToolCall {
            terminal_output: "\n".to_string(),
            ..Default::default()
        };

        let (raw_output, content, _) = accumulated.into_result_parts();

        assert!(acp_tool_call_content_to_rmcp(content, raw_output).is_empty());
    }

    #[test]
    fn acp_tool_call_content_handles_text_diff_terminal_and_image() {
        use agent_client_protocol::schema::v1::{Diff, Terminal, TerminalId, TextContent};

        let diff_block = ToolCallContent::Diff(
            Diff::new(std::path::PathBuf::from("/tmp/file.txt"), "new\n").old_text("old\n"),
        );
        let terminal_block = ToolCallContent::Terminal(Terminal::new(TerminalId::new("term-7")));
        let text_block = ToolCallContent::Content(agent_client_protocol::schema::v1::Content::new(
            ContentBlock::Text(TextContent::new("hello")),
        ));
        let image_block =
            ToolCallContent::Content(agent_client_protocol::schema::v1::Content::new(
                ContentBlock::Image(ImageContent::new("base64data", "image/png")),
            ));

        let out = acp_tool_call_content_to_rmcp(
            Some(vec![text_block, diff_block, terminal_block, image_block]),
            None,
        );

        assert_eq!(out.len(), 3, "terminal blocks produce no output");
        let serialized: Vec<String> = out
            .iter()
            .map(|c| serde_json::to_string(c).unwrap())
            .collect();
        assert!(
            serialized[0].contains("hello"),
            "text block lost: {serialized:?}"
        );
        assert!(
            serialized[1].contains("/tmp/file.txt"),
            "diff path lost: {serialized:?}"
        );
        assert!(
            serialized[1].contains("new"),
            "diff body lost: {serialized:?}"
        );
        assert!(
            serialized[2].contains("base64data"),
            "image data lost: {serialized:?}"
        );
    }

    #[test]
    fn acp_tool_call_terminal_falls_back_to_raw_output() {
        use agent_client_protocol::schema::v1::{Terminal, TerminalId};

        let terminal_block = ToolCallContent::Terminal(Terminal::new(TerminalId::new("term-1")));
        let raw_output = serde_json::Value::String("hello from shell".to_string());

        let out = acp_tool_call_content_to_rmcp(Some(vec![terminal_block]), Some(raw_output));

        assert_eq!(out.len(), 1);
        let text = out[0].as_text().unwrap();
        assert_eq!(text.text, "hello from shell");
        assert_eq!(
            text.annotations
                .as_ref()
                .and_then(|annotations| annotations.priority),
            Some(0.0)
        );
    }

    #[test]
    fn acp_tool_call_content_preserves_audience_annotations() {
        let text_block = ToolCallContent::Content(agent_client_protocol::schema::v1::Content::new(
            ContentBlock::Text(
                TextContent::new("user-only")
                    .annotations(AcpAnnotations::new().audience(vec![AcpRole::User])),
            ),
        ));
        let image_block = ToolCallContent::Content(
            agent_client_protocol::schema::v1::Content::new(ContentBlock::Image(
                ImageContent::new("base64data", "image/png")
                    .annotations(AcpAnnotations::new().audience(vec![AcpRole::Assistant])),
            )),
        );

        let out = acp_tool_call_content_to_rmcp(Some(vec![text_block, image_block]), None);

        let text_audience = out[0]
            .as_text()
            .and_then(|t| t.annotations.as_ref())
            .and_then(|a| a.audience.as_ref())
            .expect("text audience annotation should survive");
        assert!(text_audience.contains(&Role::User));
        assert!(!text_audience.contains(&Role::Assistant));
        assert_eq!(
            out[0]
                .as_text()
                .and_then(|text| text.annotations.as_ref())
                .and_then(|annotations| annotations.priority),
            Some(0.0)
        );
        let image_audience = out[1]
            .as_image()
            .and_then(|i| i.annotations.as_ref())
            .and_then(|a| a.audience.as_ref())
            .expect("image audience annotation should survive");
        assert!(image_audience.contains(&Role::Assistant));
        assert!(!image_audience.contains(&Role::User));
        assert_eq!(
            out[1]
                .as_image()
                .and_then(|image| image.annotations.as_ref())
                .and_then(|annotations| annotations.priority),
            Some(0.0)
        );
    }

    #[test]
    fn acp_tool_call_fallback_content_preserves_audience_annotations() {
        use agent_client_protocol::schema::v1::{
            AudioContent, EmbeddedResource, EmbeddedResourceResource, ResourceLink,
            TextResourceContents,
        };

        let blocks = [
            ContentBlock::Audio(
                AudioContent::new("audio-user", "audio/wav")
                    .annotations(AcpAnnotations::new().audience(vec![AcpRole::User])),
            ),
            ContentBlock::Audio(
                AudioContent::new("audio-assistant", "audio/wav")
                    .annotations(AcpAnnotations::new().audience(vec![AcpRole::Assistant])),
            ),
            ContentBlock::ResourceLink(
                ResourceLink::new("user resource", "file:///user")
                    .annotations(AcpAnnotations::new().audience(vec![AcpRole::User])),
            ),
            ContentBlock::ResourceLink(
                ResourceLink::new("assistant resource", "file:///assistant")
                    .annotations(AcpAnnotations::new().audience(vec![AcpRole::Assistant])),
            ),
            ContentBlock::Resource(
                EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
                    TextResourceContents::new("user body", "file:///user-body"),
                ))
                .annotations(AcpAnnotations::new().audience(vec![AcpRole::User])),
            ),
            ContentBlock::Resource(
                EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
                    TextResourceContents::new("assistant body", "file:///assistant-body"),
                ))
                .annotations(AcpAnnotations::new().audience(vec![AcpRole::Assistant])),
            ),
        ];
        let content = blocks
            .into_iter()
            .map(|block| {
                ToolCallContent::Content(agent_client_protocol::schema::v1::Content::new(block))
            })
            .collect();

        let out = acp_tool_call_content_to_rmcp(Some(content), None);

        assert_eq!(out.len(), 6);
        for (content, expected_role) in out.iter().zip([
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
        ]) {
            let annotations = content
                .as_text()
                .and_then(|text| text.annotations.as_ref())
                .expect("fallback content should carry annotations");
            assert_eq!(annotations.audience.as_deref(), Some(&[expected_role][..]));
            assert_eq!(annotations.priority, Some(0.0));
        }
    }

    #[test]
    fn acp_tool_call_content_falls_back_to_raw_output_when_blocks_empty() {
        let out =
            acp_tool_call_content_to_rmcp(Some(vec![]), Some(serde_json::json!({"key": "value"})));
        assert_eq!(out.len(), 1);
        let serialized = serde_json::to_string(&out[0]).unwrap();
        assert!(
            serialized.contains("key"),
            "fallback raw_output lost: {serialized}"
        );
    }

    /// Pins the tool_meta shape that the `AcpUpdate::ToolCallStart` consumer
    /// emits onto the synthesized `ToolRequest`. ACP doesn't expose a canonical
    /// tool name to clients, so we surface `kind` here as a stable categorization
    /// signal alongside the `external_dispatch` marker that bypasses agent-loop
    /// routing.
    #[test]
    fn tool_meta_pairs_external_dispatch_marker_with_acp_kind() {
        let cases = [
            (ToolKind::Execute, "execute"),
            (ToolKind::Read, "read"),
            (ToolKind::Edit, "edit"),
            (ToolKind::Other, "other"),
        ];
        for (kind, expected) in cases {
            let tool_meta = serde_json::json!({
                TOOL_META_EXTERNAL_DISPATCH_KEY: true,
                "goose.acp.kind": kind,
            });
            assert_eq!(
                tool_meta[TOOL_META_EXTERNAL_DISPATCH_KEY],
                serde_json::Value::Bool(true),
                "external_dispatch marker missing for kind={kind:?}"
            );
            assert_eq!(
                tool_meta["goose.acp.kind"],
                serde_json::Value::String(expected.to_string()),
                "goose.acp.kind serialized wrong for kind={kind:?}"
            );
        }
    }
}
