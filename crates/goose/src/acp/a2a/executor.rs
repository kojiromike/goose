use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use a2a::event::{StreamResponse, TaskArtifactUpdateEvent, TaskStatusUpdateEvent};
use a2a::{A2AError, Artifact, Message, Part, Role, TaskState, TaskStatus};
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::stream::{self, BoxStream};
use tokio_util::sync::CancellationToken;

use super::contexts::ContextSessions;
use crate::acp::server_factory::AcpServer;

const SESSION_CLIENT: &str = "a2a";
const TITLE_CHARS: usize = 60;

/// Runs each A2A task as a turn in a goose chat the user can see: one chat per
/// `contextId`, driven through the window's connection like the orchestrator's sessions.
#[derive(Clone)]
pub(super) struct GooseExecutor {
    server: Arc<AcpServer>,
    working_dir: PathBuf,
    contexts: Arc<ContextSessions>,
    running: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl GooseExecutor {
    pub(super) fn new(
        server: Arc<AcpServer>,
        working_dir: PathBuf,
        contexts: ContextSessions,
    ) -> Self {
        Self {
            server,
            working_dir,
            contexts: Arc::new(contexts),
            running: Arc::default(),
        }
    }

    async fn run(
        &self,
        context_id: &str,
        text: &str,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        let connection = self
            .server
            .client_connection()
            .ok_or("goose has no window open to run the task in")?;
        let driver = connection
            .session_driver()
            .ok_or("the goose window has disconnected")?;

        let session_id = match self.contexts.session_for(context_id).await {
            Some(session_id) if connection.session_exists(&session_id).await => session_id,
            _ => {
                let session_id = connection
                    .open_peer_session(self.working_dir.clone(), &title(text), SESSION_CLIENT)
                    .await
                    .map_err(|error| error.to_string())?;
                self.contexts
                    .remember(context_id, &session_id)
                    .await
                    .map_err(|error| error.to_string())?;
                driver.announce_session(&session_id).await;
                session_id
            }
        };

        driver.prompt(&session_id, &framed(text), cancel).await
    }
}

impl AgentExecutor for GooseExecutor {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let (task_id, context_id) = ctx.task_info();
        let text = ctx.message.as_ref().map(message_text).unwrap_or_default();
        let cancel = CancellationToken::new();
        self.running
            .lock()
            .unwrap()
            .insert(task_id.clone(), cancel.clone());
        let executor = self.clone();

        Box::pin(async_stream::stream! {
            yield Ok(status(&task_id, &context_id, TaskState::Working, None));
            let outcome = executor.run(&context_id, &text, cancel.clone()).await;
            executor.running.lock().unwrap().remove(&task_id);
            match outcome {
                Ok(reply) => {
                    yield Ok(response(&task_id, &context_id, reply));
                    yield Ok(status(&task_id, &context_id, TaskState::Completed, None));
                }
                Err(_) if cancel.is_cancelled() => {
                    yield Ok(status(&task_id, &context_id, TaskState::Canceled, None));
                }
                Err(error) => {
                    yield Ok(status(&task_id, &context_id, TaskState::Failed, Some(error)));
                }
            }
        })
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let (task_id, context_id) = ctx.task_info();
        if let Some(cancel) = self.running.lock().unwrap().get(&task_id) {
            cancel.cancel();
        }
        Box::pin(stream::once(async move {
            Ok(status(&task_id, &context_id, TaskState::Canceled, None))
        }))
    }
}

fn message_text(message: &Message) -> String {
    message
        .parts
        .iter()
        .filter_map(Part::as_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn title(text: &str) -> String {
    let first_line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut title: String = first_line.trim().chars().take(TITLE_CHARS).collect();
    if first_line.trim().chars().count() > TITLE_CHARS {
        title.push('…');
    }
    format!("A2A: {title}")
}

/// Tells the model who is asking: without this it answers as if the user typed
/// the message, and addresses its reply to them.
fn framed(text: &str) -> String {
    format!(
        "This message comes from another agent over A2A, not from the user. \
         Your final reply is sent back to that agent.\n\n{text}"
    )
}

fn status(
    task_id: &str,
    context_id: &str,
    state: TaskState,
    text: Option<String>,
) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        status: TaskStatus {
            state,
            message: text.map(|text| Message::new(Role::Agent, vec![Part::text(text)])),
            timestamp: None,
        },
        metadata: None,
    })
}

fn response(task_id: &str, context_id: &str, reply: String) -> StreamResponse {
    StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        artifact: Artifact {
            artifact_id: "response".to_string(),
            name: Some("response".to_string()),
            description: None,
            parts: vec![Part::text(reply)],
            metadata: None,
            extensions: None,
        },
        append: Some(false),
        last_chunk: Some(true),
        metadata: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_uses_the_first_line_and_truncates() {
        assert_eq!(title("\n  What changed?\nDetails"), "A2A: What changed?");
        let long = "x".repeat(TITLE_CHARS + 5);
        assert_eq!(title(&long), format!("A2A: {}…", "x".repeat(TITLE_CHARS)));
    }

    #[test]
    fn message_text_joins_every_text_part() {
        let message = Message::new(Role::User, vec![Part::text("one"), Part::text("two")]);
        assert_eq!(message_text(&message), "one\n\ntwo");
    }
}
