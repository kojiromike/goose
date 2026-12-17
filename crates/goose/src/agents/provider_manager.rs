use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use oi_kit_providers::model::ModelConfig;
use tracing::warn;

use crate::acp::agent_lock::{AgentLock, AgentOwner};
use crate::agents::StateMachineServices;
use crate::config::Config;
use crate::providers::base::Provider;
use crate::providers::provider_registry::ProviderEntry;
use crate::session::extension_data::{AcpResumeState, EnabledExtensionsState, LlmBackendChoice};
use crate::session::Session;

type SessionSlot = Arc<tokio::sync::Mutex<Option<Arc<dyn Provider>>>>;
type SharedProviders = HashMap<String, (u64, Arc<dyn Provider>)>;

/// An archived session gets no agent process of its own: reading it (a load, a
/// reconnect restoring open chats) must not start one. Prompting it unarchives it
/// first, and the turn then builds the agent.
#[derive(Debug, thiserror::Error)]
#[error("session {0} is archived; it has no agent until it is sent a message")]
pub struct ArchivedSessionError(pub String);

pub fn is_archived_session_error(error: &anyhow::Error) -> bool {
    error.is::<ArchivedSessionError>()
}

/// Another goose server on this session store already runs the session's agent;
/// a second one would fork the conversation.
#[derive(Debug, thiserror::Error)]
#[error("session {session_id}'s agent is live in another goose instance")]
pub struct AgentInAnotherInstanceError {
    pub session_id: String,
    pub owner: AgentOwner,
}

#[derive(Default)]
pub struct ProviderManager {
    shared: tokio::sync::Mutex<SharedProviders>,
    sessions: Mutex<HashMap<String, SessionSlot>>,
    /// Serves bridged platform extensions to ACP agents, which run their own tool
    /// loop and so never see goose's in-process tools.
    services: std::sync::OnceLock<std::sync::Weak<StateMachineServices>>,
    /// Where session agents are locked across processes; unset, they are not.
    agent_lock_dir: std::sync::OnceLock<PathBuf>,
    agent_locks: Mutex<HashMap<String, AgentLock>>,
    disabled_extension_keys: Arc<HashSet<String>>,
}

impl ProviderManager {
    pub(super) fn with_disabled_extensions(disabled_extension_keys: Arc<HashSet<String>>) -> Self {
        Self {
            disabled_extension_keys,
            ..Self::default()
        }
    }

    pub fn set_services(&self, services: std::sync::Weak<StateMachineServices>) {
        let _ = self.services.set(services);
    }

    pub fn enable_agent_locks(&self, dir: PathBuf) {
        let _ = self.agent_lock_dir.set(dir);
    }

    /// The lock for an agent about to start; `None` when locking is off, this
    /// process already holds it, or the lock file cannot be opened (the agent then
    /// starts unguarded).
    async fn acquire_agent_lock(&self, session_id: &str) -> Result<Option<AgentLock>> {
        let Some(dir) = self.agent_lock_dir.get() else {
            return Ok(None);
        };
        if self.agent_locks.lock().unwrap().contains_key(session_id) {
            return Ok(None);
        }
        match AgentLock::try_acquire(dir, session_id, &AgentOwner::this_process()).await {
            Ok(Ok(lock)) => Ok(Some(lock)),
            Ok(Err(owner)) => Err(AgentInAnotherInstanceError {
                session_id: session_id.to_string(),
                owner,
            }
            .into()),
            Err(error) => {
                warn!(session_id, %error, "Failed to open the session's agent lock");
                Ok(None)
            }
        }
    }

    pub async fn provider_for(&self, session: &Session) -> Result<Arc<dyn Provider>> {
        let name = provider_name_for(session)?;
        let slot = self.slot(&session.id);
        let mut slot = slot.lock().await;
        if let Some(provider) = slot.as_ref().filter(|p| p.get_name() == name) {
            return Ok(provider.clone());
        }

        let entry = crate::providers::get_from_registry(&name).await?;
        if !entry.session_bound() {
            let provider = self.shared(&name, &entry).await?;
            *slot = None;
            return Ok(provider);
        }
        if session.archived_at.is_some() {
            return Err(ArchivedSessionError(session.id.clone()).into());
        }
        let agent_lock = self.acquire_agent_lock(&session.id).await?;

        let mut extensions = EnabledExtensionsState::extensions_or_default(
            Some(&session.extension_data),
            Config::global(),
        );
        extensions.retain(|config| !self.disabled_extension_keys.contains(&config.key()));
        let extensions = match self.services.get().and_then(|weak| weak.upgrade()) {
            Some(services) => {
                crate::acp::bridge_platform_extensions(&name, &session.id, extensions, &services)
                    .await
            }
            None => extensions,
        };
        // An ACP agent session the user asked to resume is recorded on the session,
        // so every provider rebuilt for it (model or backend change) resumes it too.
        let provider = crate::acp::resume_context::with_goose_session_id(
            session.id.clone(),
            crate::acp::resume_context::with_resume_session_id(
                AcpResumeState::session_id_from(&session.extension_data),
                crate::acp::resume_context::with_session_backend(
                    self.backend_choice(&name, session).await,
                    entry.create_with_working_dir(extensions, session.working_dir.clone()),
                ),
            ),
        )
        .await?;
        let model_config = entry.normalize_model_config(model_config_for(session)?)?;
        if let Err(e) = provider.apply_model_selection(&model_config).await {
            warn!("Failed to apply model selection to provider: {e}");
        }
        provider
            .update_mode(&session.id, session.goose_mode)
            .await
            .map_err(|e| anyhow!("Failed to propagate mode to provider: {e}"))?;
        *slot = Some(provider.clone());
        if let Some(lock) = agent_lock {
            self.agent_locks
                .lock()
                .unwrap()
                .insert(session.id.clone(), lock);
        }
        Ok(provider)
    }

    /// The backend the session runs on. A chat that has never run and chose
    /// none may be given the subscription with the most usage left. A chat goose
    /// placed that way is checked again each time its agent is (re)built, and
    /// moved when another account has clearly more left. Either is recorded so
    /// the chat stays on it until the next check.
    async fn backend_choice(
        &self,
        provider_name: &str,
        session: &Session,
    ) -> Option<crate::acp::LlmBackendKind> {
        let picked = match LlmBackendChoice::read(&session.extension_data) {
            Some(choice) if choice.movable() => {
                match crate::acp::repick_backend(provider_name, choice.backend).await {
                    Some(moved) => moved,
                    None => return Some(choice.backend),
                }
            }
            Some(choice) => return Some(choice.backend),
            None if AcpResumeState::session_id_from(&session.extension_data).is_some() => {
                return None
            }
            None => crate::acp::pick_backend_for_new_chat(provider_name).await?,
        };
        if let Some(services) = self.services.get().and_then(|weak| weak.upgrade()) {
            if let Err(error) = record_backend_choice(&services, &session.id, picked).await {
                warn!(session_id = %session.id, "Failed to record the picked backend: {error:#}");
            }
        }
        Some(picked)
    }

    /// The provider already serving the session, if any; never builds one.
    pub async fn pinned(&self, session: &Session) -> Option<Arc<dyn Provider>> {
        let name = provider_name_for(session).ok()?;
        self.slot(&session.id)
            .lock()
            .await
            .clone()
            .filter(|provider| provider.get_name() == name)
    }

    pub async fn set_provider(&self, session_id: &str, provider: Arc<dyn Provider>) {
        *self.slot(session_id).lock().await = Some(provider);
    }

    /// Sessions holding a provider of their own: for a CLI-agent provider, a running
    /// subprocess, so this is what "still costing something" means. A slot being
    /// filled right now is skipped rather than waited on.
    pub fn loaded(&self) -> Vec<(String, Arc<dyn Provider>)> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(session_id, slot)| {
                let provider = slot.try_lock().ok()?.clone()?;
                Some((session_id.clone(), provider))
            })
            .collect()
    }

    pub fn release(&self, session_id: &str) {
        self.sessions.lock().unwrap().remove(session_id);
        self.agent_locks.lock().unwrap().remove(session_id);
    }

    fn slot(&self, session_id: &str) -> SessionSlot {
        self.sessions
            .lock()
            .unwrap()
            .entry(session_id.to_string())
            .or_default()
            .clone()
    }

    async fn shared(&self, name: &str, entry: &ProviderEntry) -> Result<Arc<dyn Provider>> {
        let generation = Config::global().generation();
        let mut shared = self.shared.lock().await;
        if let Some((cached_generation, provider)) = shared.get(name) {
            if *cached_generation == generation {
                return Ok(provider.clone());
            }
        }
        let provider = entry.create(Vec::new()).await?;
        shared.insert(name.to_string(), (generation, provider.clone()));
        Ok(provider)
    }
}

pub fn provider_name_for(session: &Session) -> Result<String> {
    match &session.provider_name {
        Some(name) => Ok(name.clone()),
        None => Config::global()
            .get_goose_provider()
            .map_err(|_| anyhow!("Could not configure agent: missing provider")),
    }
}

pub fn model_config_for(session: &Session) -> Result<ModelConfig> {
    if let Some(model_config) = &session.model_config {
        return Ok(model_config.clone());
    }
    let config = Config::global();
    let provider_name = provider_name_for(session)?;
    let model_name = config
        .get_goose_model()
        .map_err(|_| anyhow!("Could not resolve model config: missing model"))?;
    crate::model_config::model_config_from_user_config(&provider_name, &model_name)
        .map_err(|e| anyhow!("Could not resolve model config: {e}"))
}

async fn record_backend_choice(
    services: &StateMachineServices,
    session_id: &str,
    backend: crate::acp::LlmBackendKind,
) -> Result<()> {
    use crate::session::ExtensionState;

    let session = services
        .session_manager
        .get_session(session_id, false)
        .await?;
    let mut extension_data = session.extension_data;
    LlmBackendChoice::picked(backend).to_extension_data(&mut extension_data)?;
    services
        .session_manager
        .update(session_id)
        .extension_data(extension_data)
        .apply()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn archived_session_gets_no_agent_of_its_own() {
        let session = Session {
            id: "archived".to_string(),
            provider_name: Some("claude-acp".to_string()),
            archived_at: Some(chrono::Utc::now()),
            ..Session::default()
        };
        let providers = ProviderManager::default();

        let error = providers.provider_for(&session).await.err().unwrap();

        assert!(is_archived_session_error(&error), "{error}");
        assert!(providers.loaded().is_empty());
    }

    #[tokio::test]
    async fn session_live_in_another_instance_gets_no_second_agent() {
        let dir = tempfile::tempdir().unwrap();
        let other = AgentOwner {
            pid: std::process::id().wrapping_add(1),
            launched_at: Some(1_764_000_000_000),
        };
        let _held = AgentLock::try_acquire(dir.path(), "busy", &other)
            .await
            .unwrap()
            .unwrap();
        let session = Session {
            id: "busy".to_string(),
            provider_name: Some("claude-acp".to_string()),
            ..Session::default()
        };
        let providers = ProviderManager::default();
        providers.enable_agent_locks(dir.path().to_path_buf());

        let error = providers.provider_for(&session).await.err().unwrap();

        let refused = error
            .downcast_ref::<AgentInAnotherInstanceError>()
            .unwrap_or_else(|| panic!("unexpected error: {error}"));
        assert_eq!(refused.owner, other);
        assert!(providers.loaded().is_empty());
    }
}
