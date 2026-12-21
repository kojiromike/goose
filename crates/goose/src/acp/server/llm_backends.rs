use super::*;
use crate::acp::llm_backend::{
    backend_kind, load_settings, save_settings, LlmBackend, LlmBackendKind, LlmBackendSettings,
    VertexRouting,
};
use crate::providers::gcloud_adc::{self, AdcStatus};
use crate::session::{ExtensionState, LlmBackendChoice};

const ANTHROPIC_ID: &str = "anthropic";
const VERTEX_ID: &str = "vertex";
const TOKEN_ACCOUNT_ID: &str = "token_account";

impl AcpConnection {
    pub(super) async fn on_read_llm_backend(
        &self,
        req: ReadLlmBackendRequest,
    ) -> Result<LlmBackendStatusResponse, agent_client_protocol::Error> {
        let provider = self.session_provider(&req.session_id).await?;
        let Some(state) = provider.llm_backend_state() else {
            return Ok(LlmBackendStatusResponse::default());
        };

        let settings = load_settings(Config::global(), provider.get_name());
        let settings = for_session(&settings, self.backend_choice(&req.session_id).await?);
        Ok(status(
            &settings,
            state.in_use,
            google_cloud_status(&settings).await,
        ))
    }

    /// The backend a new chat on `provider` starts on. There is no agent to
    /// ask whether it supports backends, so a provider counts as supporting
    /// them once a backend has been saved for it; until then a new chat uses
    /// the agent's own login, which the home screen need not spell out.
    ///
    /// With `pick_by_usage` on, the saved selection is only the fallback, so
    /// this asks the same picker a new chat does. Its readings are cached, so
    /// a chat started soon after lands where this said it would.
    pub(super) async fn on_read_default_llm_backend(
        &self,
        req: ReadDefaultLlmBackendRequest,
    ) -> Result<LlmBackendStatusResponse, agent_client_protocol::Error> {
        let settings = load_settings(Config::global(), &req.provider);
        let picked = crate::acp::pick_backend_for_new_chat(&req.provider).await;
        Ok(default_status(
            &settings,
            picked,
            google_cloud_status(&settings).await,
        ))
    }

    pub(super) async fn on_configure_llm_backend(
        &self,
        req: ConfigureLlmBackendRequest,
    ) -> Result<LlmBackendStatusResponse, agent_client_protocol::Error> {
        let provider = self.session_provider(&req.session_id).await?;
        let Some(state) = provider.llm_backend_state() else {
            return Ok(LlmBackendStatusResponse::default());
        };

        let config = Config::global();
        let mut settings = load_settings(config, provider.get_name());
        settings.vertex = req.vertex.map(|vertex| VertexRouting {
            project_id: vertex.project_id,
            region: vertex.region,
            base_url: vertex.base_url,
        });
        if let Some(model) = req.vertex_model.filter(|model| !model.trim().is_empty()) {
            settings.remember_model(LlmBackendKind::Vertex, model.trim());
        }
        save_settings(config, provider.get_name(), &settings).internal_err()?;

        let settings = for_session(&settings, self.backend_choice(&req.session_id).await?);
        Ok(status(
            &settings,
            state.in_use,
            google_cloud_status(&settings).await,
        ))
    }

    pub(super) async fn on_set_llm_backend(
        &self,
        req: SetLlmBackendRequest,
    ) -> Result<LlmBackendStatusResponse, agent_client_protocol::Error> {
        let provider = self.session_provider(&req.session_id).await?;
        if provider.llm_backend_state().is_none() {
            return Err(agent_client_protocol::Error::invalid_params().data(format!(
                "{} does not support choosing an LLM backend",
                provider.get_name()
            )));
        }

        let kind = match req.backend.as_deref() {
            None => None,
            Some(id) => Some(backend_kind(id).ok_or_else(|| {
                agent_client_protocol::Error::invalid_params()
                    .data(format!("Unknown LLM backend: {id}"))
            })?),
        };

        let config = Config::global();
        let saved = load_settings(config, provider.get_name());
        // A session that chose its own backend switches only itself; any other
        // session's switch moves the default, as it always has.
        let choice = self.backend_choice(&req.session_id).await?;
        let mut settings = for_session(&saved, choice);
        let backend = match kind {
            Some(kind) => {
                if settings.requires_model(kind) {
                    return Err(agent_client_protocol::Error::invalid_params().data(
                        "Choose a model for Vertex AI in its settings first: a Vertex project enables models one by one, so this session's model may not exist there",
                    ));
                }
                settings.backend(kind).map_err(|error| {
                    agent_client_protocol::Error::invalid_params().data(error.to_string())
                })?
            }
            None => None,
        };

        if needs_google_cloud(backend.as_ref()) {
            self.ensure_google_cloud_signin(req.sign_in).await?;
        }

        let needs_restart = requires_restart(&settings, backend.as_ref());

        // The restart replaces the agent the running turn is talking to, which
        // would strand that turn's answer in a process nothing is reading.
        if needs_restart && self.has_active_run(&req.session_id) {
            return Err(agent_client_protocol::Error::invalid_params().data(
                "This chat is mid-response. Let it finish or stop it first: switching backend restarts its agent.",
            ));
        }

        if let (Some(leaving), Some(model)) = (settings.active, req.current_model.as_deref()) {
            settings.remember_model(leaving, model);
        }
        settings.active = kind;
        match choice {
            Some(_) => {
                self.set_backend_choice(&req.session_id, kind).await?;
                let remembered = LlmBackendSettings {
                    active: saved.active,
                    ..settings.clone()
                };
                save_settings(config, provider.get_name(), &remembered).internal_err()?;
            }
            None => save_settings(config, provider.get_name(), &settings).internal_err()?,
        }

        if needs_restart {
            // After the save: the replacement agent reads its backend from the
            // stored selection, or from the session's own choice.
            self.restart_session_on_backend(&req.session_id, &settings, kind)
                .await?;
        } else {
            provider
                .set_llm_backend(backend.clone())
                .await
                .internal_err()?;
        }

        // Read the session's backend back rather than assuming the save moved
        // it: whether the switch reached this session is the whole question.
        // A restart replaced the provider, so ask the session for it again.
        let provider = self.session_provider(&req.session_id).await?;
        let in_use = provider.llm_backend_state().and_then(|state| state.in_use);
        Ok(status(
            &settings,
            in_use,
            google_cloud_status(&settings).await,
        ))
    }

    /// Moves a live session onto `kind` by replacing its agent with one started
    /// for that backend, resuming the conversation into it.
    ///
    /// The model moves with it: backends spell model ids differently, and a
    /// Vertex project enables them one by one, so carrying the outgoing
    /// backend's id across would strand the session on a model the new one
    /// does not serve.
    async fn restart_session_on_backend(
        &self,
        session_id: &str,
        settings: &LlmBackendSettings,
        kind: Option<LlmBackendKind>,
    ) -> Result<(), agent_client_protocol::Error> {
        let provider_name = self
            .session_provider(session_id)
            .await?
            .get_name()
            .to_string();
        let current_model_config = self
            .services
            .model_config_for_session(session_id)
            .await
            .internal_err_ctx("Failed to resolve model config")?;
        let model = model_for_switch(settings, kind, &current_model_config.model_name);
        let model_config =
            crate::model_config::model_config_from_user_config_with_session_settings(
                &provider_name,
                model,
                Some(&current_model_config),
                None,
                None,
            )
            .invalid_params_err_ctx("Invalid model config")?;

        // The backend is fixed in the agent's spawn environment, so only a new
        // provider (a new agent process) can move the chat onto it.
        self.services.providers.release(session_id);
        self.services
            .switch_provider(session_id, &provider_name, model_config)
            .await
            .internal_err_ctx("Failed to restart this chat on the selected backend")?;
        self.subscribe_thinking_effort_updates(session_id).await;
        Ok(())
    }

    /// Moves a chat goose placed on a subscription to the other one, when its
    /// agent compacted since the last turn and the other account has clearly
    /// more left. Called as a turn starts, before the prompt reaches the agent.
    ///
    /// A compaction already threw away the prompt cache, so restarting the
    /// agent on another account costs nothing more there. Anything that keeps
    /// the agent busy between turns (a background command, a permission
    /// prompt, an unprompted run) would die with it, so the chat stays put.
    /// Failing to move is logged and never fails the turn.
    pub(super) async fn move_after_compaction(&self, session_id: &str) {
        if let Err(error) = self.try_move_after_compaction(session_id).await {
            tracing::warn!(
                session_id,
                "Could not move a compacted chat to another account: {error:#}"
            );
        }
    }

    async fn try_move_after_compaction(&self, session_id: &str) -> anyhow::Result<()> {
        let session = self
            .services
            .session_manager
            .get_session(session_id, false)
            .await?;
        let Some(provider) = self.services.providers.pinned(&session).await else {
            return Ok(());
        };
        if !provider.take_compaction() {
            return Ok(());
        }
        let Some(choice) = LlmBackendChoice::read(&session.extension_data) else {
            return Ok(());
        };
        if !choice.movable() {
            return Ok(());
        }
        if let Some(work) = provider
            .activity()
            .and_then(|activity| work_between_turns(&activity, crate::acp::activity::now_ms()))
        {
            tracing::info!(
                session_id,
                work,
                "A compacted chat stays on its account: its agent has work running"
            );
            return Ok(());
        }
        let provider_name = provider.get_name().to_string();
        drop(provider);
        let Some(moved) = crate::acp::repick_backend(&provider_name, choice.backend).await else {
            return Ok(());
        };

        // Record the move first: the replacement agent reads its backend from it.
        let mut extension_data = session.extension_data;
        LlmBackendChoice::picked(moved).to_extension_data(&mut extension_data)?;
        self.services
            .session_manager
            .update(session_id)
            .extension_data(extension_data)
            .apply()
            .await?;

        // Both accounts serve the same model ids, so the model stays as it is.
        let model_config = self.services.model_config_for_session(session_id).await?;
        self.services.providers.release(session_id);
        self.services
            .switch_provider(session_id, &provider_name, model_config)
            .await?;
        self.subscribe_thinking_effort_updates(session_id).await;
        tracing::info!(
            session_id,
            from = backend_id(choice.backend),
            to = backend_id(moved),
            "Moved a compacted chat to the account with more left"
        );
        Ok(())
    }

    /// Signing in opens a browser, so it only happens when the user asked for
    /// this backend; otherwise the caller gets an error it can offer to fix.
    async fn ensure_google_cloud_signin(
        &self,
        sign_in: bool,
    ) -> Result<(), agent_client_protocol::Error> {
        if gcloud_adc::status().await.is_ready() {
            return Ok(());
        }
        if !sign_in {
            return Err(agent_client_protocol::Error::auth_required()
                .data("Vertex AI needs a Google Cloud sign-in"));
        }

        gcloud_adc::ensure_ready(|line| tracing::info!(target: "gcloud", "{line}"))
            .await
            .internal_err()?;
        Ok(())
    }

    /// The backend this session chose for itself, if it did.
    async fn backend_choice(
        &self,
        session_id: &str,
    ) -> Result<Option<LlmBackendKind>, agent_client_protocol::Error> {
        let session = self
            .services
            .session_manager
            .get_session(session_id, false)
            .await
            .internal_err()?;
        Ok(LlmBackendChoice::of(&session.extension_data))
    }

    async fn set_backend_choice(
        &self,
        session_id: &str,
        kind: Option<LlmBackendKind>,
    ) -> Result<(), agent_client_protocol::Error> {
        let session = self
            .services
            .session_manager
            .get_session(session_id, false)
            .await
            .internal_err()?;
        let mut extension_data = session.extension_data;
        match kind {
            Some(backend) => LlmBackendChoice::chosen(backend)
                .to_extension_data(&mut extension_data)
                .internal_err()?,
            None => {
                LlmBackendChoice::remove_from(&mut extension_data);
            }
        }
        self.services
            .session_manager
            .update(session_id)
            .extension_data(extension_data)
            .apply()
            .await
            .internal_err()
    }

    async fn session_provider(
        &self,
        session_id: &str,
    ) -> Result<Arc<dyn Provider>, agent_client_protocol::Error> {
        self.services.provider(session_id).await.internal_err()
    }
}

/// The settings as one session sees them: its own backend choice, if it made
/// one, stands in for the saved default.
fn for_session(
    settings: &LlmBackendSettings,
    choice: Option<LlmBackendKind>,
) -> LlmBackendSettings {
    match choice {
        Some(kind) => LlmBackendSettings {
            active: Some(kind),
            ..settings.clone()
        },
        None => settings.clone(),
    }
}

/// The work a restart would kill, if the agent has any.
///
/// An unprompted run counts only while it is still reporting. claude-agent-acp
/// marks the end of a run it started itself on the run's usage report, and a
/// run that produced no answer, such as an idle compaction, sends none. Such a
/// run would otherwise look open until the next turn, which is exactly when
/// this is asked.
fn work_between_turns(
    activity: &oi_kit_providers::base::ProviderActivity,
    now: i64,
) -> Option<&'static str> {
    use crate::acp::activity::UNPROMPTED_RUN_GAP_MS;

    if !activity.background_tasks_started_at.is_empty() {
        return Some("background task");
    }
    if activity.pending_permissions > 0 {
        return Some("permission prompt");
    }
    activity
        .last_unprompted_update_at
        .filter(|at| now - at <= UNPROMPTED_RUN_GAP_MS)
        .map(|_| "unprompted run")
}

fn needs_google_cloud(backend: Option<&LlmBackend>) -> bool {
    matches!(backend, Some(LlmBackend::Vertex(_)))
}

/// Whether moving to `next` needs the session's agent replaced rather than
/// switched in place.
///
/// Routing sent over the wire reaches a live agent. A backend carried in the
/// child's environment does not: it is fixed when that child starts, so both
/// arriving at one and leaving one take a new child.
fn requires_restart(settings: &LlmBackendSettings, next: Option<&LlmBackend>) -> bool {
    let arriving_by_env = next.is_some_and(|backend| !backend.is_routable());
    let leaving_by_env = settings
        .active
        .and_then(|kind| settings.backend(kind).ok().flatten())
        .is_some_and(|previous| !previous.is_routable());
    arriving_by_env || leaving_by_env
}

/// The model a session restarted onto `kind` should run.
///
/// Each backend remembers the model it was last used with, because the ids are
/// spelled differently and a Vertex project enables them one at a time. Only a
/// backend nothing is remembered for keeps the outgoing model.
fn model_for_switch<'a>(
    settings: &'a LlmBackendSettings,
    kind: Option<LlmBackendKind>,
    current: &'a str,
) -> &'a str {
    kind.and_then(|kind| settings.model_for(kind))
        .unwrap_or(current)
}

fn backend_id(kind: LlmBackendKind) -> String {
    crate::acp::llm_backend::backend_id(kind).to_string()
}

/// Only report credential state once Vertex is on the table: an Anthropic-only
/// user should never see a Google Cloud line, and the check mints a token.
async fn google_cloud_status(settings: &LlmBackendSettings) -> Option<AdcStatus> {
    if settings.vertex.is_none() && settings.active != Some(LlmBackendKind::Vertex) {
        return None;
    }
    Some(gcloud_adc::status().await)
}

/// `in_use` is the backend this session's agent was started for, which is the
/// one it bills. It differs from the saved selection whenever the choice was
/// made after the agent started, and a checkmark on the saved selection would
/// then point at an account this session never reaches.
fn status(
    settings: &LlmBackendSettings,
    in_use: Option<LlmBackendKind>,
    google_cloud: Option<AdcStatus>,
) -> LlmBackendStatusResponse {
    let vertex_configured = settings.backend(LlmBackendKind::Vertex).is_ok()
        && !settings.requires_model(LlmBackendKind::Vertex);
    let mut options = vec![
        LlmBackendOptionDto {
            id: ANTHROPIC_ID.to_string(),
            label: account_label(settings, LlmBackendKind::Anthropic, "Anthropic API"),
            configured: true,
            detail: Some(
                settings
                    .anthropic_base_url
                    .clone()
                    .unwrap_or_else(|| "Your Claude Code login".to_string()),
            ),
            model: settings
                .model_for(LlmBackendKind::Anthropic)
                .map(str::to_string),
        },
        LlmBackendOptionDto {
            id: VERTEX_ID.to_string(),
            label: "Vertex AI".to_string(),
            configured: vertex_configured,
            detail: vertex_detail(settings, vertex_configured),
            model: settings
                .model_for(LlmBackendKind::Vertex)
                .map(str::to_string),
        },
    ];
    // Most users have one subscription, so the option appears only once a
    // token reference for another one is in config.yaml.
    if settings.backend(LlmBackendKind::TokenAccount).is_ok() {
        options.push(LlmBackendOptionDto {
            id: TOKEN_ACCOUNT_ID.to_string(),
            label: account_label(
                settings,
                LlmBackendKind::TokenAccount,
                "Anthropic API (token account)",
            ),
            configured: true,
            detail: Some("A Claude login reached by its setup-token".to_string()),
            model: settings
                .model_for(LlmBackendKind::TokenAccount)
                .map(str::to_string),
        });
    }
    LlmBackendStatusResponse {
        supported: true,
        applies_next_session: settings.active != in_use,
        active: in_use.map(backend_id),
        selected: settings.active.map(backend_id),
        options,
        vertex: settings.vertex.as_ref().map(|vertex| VertexRoutingDto {
            project_id: vertex.project_id.clone(),
            region: vertex.region.clone(),
            base_url: vertex.base_url.clone(),
        }),
        google_cloud: google_cloud.map(google_cloud_dto),
    }
}

/// What a chat not yet started would run on: the usage pick when there is one,
/// else the saved selection. `active` names it; `selected` stays the saved
/// selection, and nothing is pending, because no chat is running yet.
fn default_status(
    settings: &LlmBackendSettings,
    picked: Option<LlmBackendKind>,
    google_cloud: Option<AdcStatus>,
) -> LlmBackendStatusResponse {
    if *settings == LlmBackendSettings::default() {
        return LlmBackendStatusResponse::default();
    }
    LlmBackendStatusResponse {
        applies_next_session: false,
        ..status(settings, picked.or(settings.active), google_cloud)
    }
}

/// A subscription is named by the account it signs in as once one is
/// configured: "token account" says nothing about which login that is.
fn account_label(settings: &LlmBackendSettings, kind: LlmBackendKind, fallback: &str) -> String {
    settings.account_for(kind).unwrap_or(fallback).to_string()
}

fn vertex_detail(settings: &LlmBackendSettings, configured: bool) -> Option<String> {
    if !configured {
        return Some("Set a Google Cloud project, region and model to use Vertex AI".to_string());
    }
    settings.vertex.as_ref().map(|vertex| {
        let model = settings.model_for(LlmBackendKind::Vertex).unwrap_or("");
        format!("{} · {} · {}", vertex.project_id, vertex.region, model)
    })
}

fn google_cloud_dto(status: AdcStatus) -> GoogleCloudAuthDto {
    match status {
        AdcStatus::Ready { account } => GoogleCloudAuthDto {
            state: "ready".to_string(),
            account,
            detail: None,
        },
        AdcStatus::NotConfigured => GoogleCloudAuthDto {
            state: "not_configured".to_string(),
            account: None,
            detail: None,
        },
        AdcStatus::Invalid { detail } => GoogleCloudAuthDto {
            state: "invalid".to_string(),
            account: None,
            detail: Some(detail),
        },
    }
}

#[cfg(test)]
mod tests {
    fn activity_with(
        background: usize,
        permissions: u32,
        unprompted_at: Option<i64>,
    ) -> oi_kit_providers::base::ProviderActivity {
        oi_kit_providers::base::ProviderActivity {
            background_tasks_started_at: vec![0; background],
            pending_permissions: permissions,
            last_unprompted_update_at: unprompted_at,
            ..Default::default()
        }
    }

    /// 2026-12-17: every compacted chat stayed put, because an idle
    /// compaction's run never reported its end.
    #[test]
    fn a_quiet_unprompted_run_is_over() {
        let now = 1_000_000;
        assert_eq!(
            work_between_turns(&activity_with(0, 0, Some(now - 5 * 60_000)), now),
            None
        );
        assert_eq!(
            work_between_turns(&activity_with(0, 0, Some(now - 1_000)), now),
            Some("unprompted run")
        );
    }

    #[test]
    fn background_work_and_permission_prompts_keep_a_chat_in_place() {
        assert_eq!(
            work_between_turns(&activity_with(1, 0, None), 0),
            Some("background task")
        );
        assert_eq!(
            work_between_turns(&activity_with(0, 1, None), 0),
            Some("permission prompt")
        );
        assert_eq!(work_between_turns(&activity_with(0, 0, None), 0), None);
    }

    use super::*;

    fn vertex_backend() -> LlmBackend {
        LlmBackend::Vertex(VertexRouting {
            project_id: "my-project".to_string(),
            region: "us-east5".to_string(),
            base_url: None,
        })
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
            models: Default::default(),
            accounts: Default::default(),
            proxy: None,
        }
    }

    /// A project and region are not enough: without a model, selecting Vertex
    /// would carry over one it does not offer.
    #[test]
    fn vertex_is_not_configured_until_it_has_a_model() {
        let response = status(&vertex_settings(), Some(LlmBackendKind::Vertex), None);

        let vertex = &response.options[1];
        assert!(!vertex.configured);
        assert!(vertex.detail.as_deref().unwrap().contains("model"));
    }

    /// Selecting Anthropic hands routing back to the agent's own login rather
    /// than pointing it at the first-party API, which would 401.
    /// Saving a backend the agent must be started with is a success with a
    /// caveat, not a failure — reporting it as an error made every switch look
    /// broken.
    #[test]
    fn a_backend_applied_at_startup_is_reported_not_raised() {
        let response = status(&vertex_settings(), None, None);

        assert!(response.applies_next_session);
        assert_eq!(response.selected.as_deref(), Some("vertex"));
    }

    /// The checkmark answers "where does this session's money go", so it
    /// follows the running agent, not the setting. Saving Vertex while a
    /// session is already up on the Claude Code login leaves that session
    /// billing the login until it restarts.
    #[test]
    fn the_check_follows_the_session_not_the_saved_selection() {
        let response = status(&vertex_settings(), Some(LlmBackendKind::Anthropic), None);

        assert_eq!(response.active.as_deref(), Some("anthropic"));
        assert_eq!(response.selected.as_deref(), Some("vertex"));
        assert!(response.applies_next_session);
    }

    #[test]
    fn a_session_started_on_the_saved_backend_is_not_reported_as_pending() {
        let response = status(&vertex_settings(), Some(LlmBackendKind::Vertex), None);

        assert_eq!(response.active.as_deref(), Some("vertex"));
        assert_eq!(response.selected.as_deref(), Some("vertex"));
        assert!(!response.applies_next_session);
    }

    #[test]
    fn the_anthropic_option_describes_the_agents_own_login() {
        let response = status(&LlmBackendSettings::default(), None, None);

        let anthropic = &response.options[0];
        assert!(anthropic.configured);
        assert_eq!(anthropic.detail.as_deref(), Some("Your Claude Code login"));
    }

    #[test]
    fn a_token_account_is_offered_only_once_configured() {
        let unconfigured = status(&LlmBackendSettings::default(), None, None);
        assert!(unconfigured
            .options
            .iter()
            .all(|option| option.id != TOKEN_ACCOUNT_ID));

        let settings = LlmBackendSettings {
            token_account: Some(crate::acp::llm_backend::TokenAccount {
                token_ref: "op://vault/item/token".to_string(),
            }),
            ..LlmBackendSettings::default()
        };
        let response = status(&settings, None, None);
        let token = response
            .options
            .iter()
            .find(|option| option.id == TOKEN_ACCOUNT_ID)
            .expect("token account option");
        assert!(token.configured);
        assert!(!token.detail.as_deref().unwrap().contains("op://"));
    }

    /// Leaving the token account for the main login has to drop the token
    /// from the agent's environment, which only a new agent can do.
    #[test]
    fn leaving_the_token_account_restarts_the_session() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::TokenAccount),
            token_account: Some(crate::acp::llm_backend::TokenAccount {
                token_ref: "op://vault/item/token".to_string(),
            }),
            ..LlmBackendSettings::default()
        };

        assert!(requires_restart(&settings, None));
    }

    #[test]
    fn an_unconfigured_vertex_option_says_what_is_missing() {
        let response = status(&LlmBackendSettings::default(), None, None);

        let vertex = &response.options[1];
        assert!(!vertex.configured);
        assert!(vertex.detail.as_deref().unwrap().contains("project"));
        assert_eq!(response.active, None);
        assert!(response.google_cloud.is_none());
    }

    #[test]
    fn a_configured_vertex_option_shows_its_project_region_and_model() {
        let mut settings = vertex_settings();
        settings.remember_model(LlmBackendKind::Vertex, "claude-opus-5@20260514");

        let response = status(
            &settings,
            Some(LlmBackendKind::Vertex),
            Some(AdcStatus::Ready {
                account: Some("dev@example.com".to_string()),
            }),
        );

        let vertex = &response.options[1];
        assert!(vertex.configured);
        assert_eq!(
            vertex.detail.as_deref(),
            Some("my-project · us-east5 · claude-opus-5@20260514")
        );
        assert_eq!(vertex.model.as_deref(), Some("claude-opus-5@20260514"));
        assert_eq!(response.active.as_deref(), Some("vertex"));
        assert_eq!(
            response.google_cloud.unwrap().account.as_deref(),
            Some("dev@example.com")
        );
    }

    /// The case that cost real money: Vertex arrives in the child's
    /// environment, so a session already up on the Claude Code login only
    /// reaches it by starting a new child.
    #[test]
    fn arriving_at_an_environment_carried_backend_restarts_the_session() {
        let settings = LlmBackendSettings::default();

        assert!(requires_restart(&settings, Some(&vertex_backend())));
    }

    /// Symmetric: the environment cannot be unset on a running child either, so
    /// going back to the Claude Code login is just as much a restart.
    #[test]
    fn leaving_an_environment_carried_backend_restarts_the_session() {
        let settings = vertex_settings();

        assert!(requires_restart(&settings, None));
    }

    /// A gateway is installed over the wire, which a live agent accepts — and a
    /// restart there would cost a conversation replay for nothing.
    #[test]
    fn a_routable_backend_is_installed_without_a_restart() {
        let settings = LlmBackendSettings {
            anthropic_base_url: Some("https://gateway.internal".to_string()),
            ..LlmBackendSettings::default()
        };
        let gateway = LlmBackend::AnthropicGateway {
            base_url: "https://gateway.internal".to_string(),
        };

        assert!(!requires_restart(&settings, Some(&gateway)));
    }

    /// Carrying `claude-opus-5[1m]` onto Vertex strands the session on an id
    /// that project does not serve, so the switch takes the model with it.
    #[test]
    fn a_restart_lands_on_the_model_the_new_backend_remembers() {
        let mut settings = vertex_settings();
        settings.remember_model(LlmBackendKind::Vertex, "claude-opus-5@20260514");

        let model = model_for_switch(&settings, Some(LlmBackendKind::Vertex), "claude-opus-5[1m]");

        assert_eq!(model, "claude-opus-5@20260514");
    }

    #[test]
    fn a_backend_with_no_remembered_model_keeps_the_current_one() {
        let settings = LlmBackendSettings::default();

        let model = model_for_switch(
            &settings,
            Some(LlmBackendKind::Anthropic),
            "claude-opus-5[1m]",
        );

        assert_eq!(model, "claude-opus-5[1m]");
    }

    /// A session spawned on the token account reports that account as its
    /// selection, not the default the other chats start on.
    #[test]
    fn a_sessions_own_choice_stands_in_for_the_default() {
        let saved = vertex_settings();

        let session = for_session(&saved, Some(LlmBackendKind::TokenAccount));
        assert_eq!(session.active, Some(LlmBackendKind::TokenAccount));
        assert_eq!(session.vertex, saved.vertex);

        assert_eq!(for_session(&saved, None), saved);
    }

    /// The home screen checks the backend the next chat starts on, and has
    /// nothing running that could disagree with it.
    #[test]
    fn a_new_chat_is_reported_on_the_saved_backend() {
        let response = default_status(&vertex_settings(), None, None);

        assert!(response.supported);
        assert_eq!(response.active.as_deref(), Some("vertex"));
        assert_eq!(response.selected.as_deref(), Some("vertex"));
        assert!(!response.applies_next_session);
    }

    #[test]
    fn a_provider_with_nothing_saved_reports_no_backends() {
        let response = default_status(&LlmBackendSettings::default(), None, None);

        assert!(!response.supported);
        assert!(response.options.is_empty());
    }

    /// With picking by usage on, the next chat goes where the picker sends it,
    /// not to the saved selection, and the home screen must say so.
    #[test]
    fn a_new_chat_is_reported_on_the_usage_pick() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::Anthropic),
            token_account: Some(crate::acp::llm_backend::TokenAccount {
                token_ref: "op://vault/item/token".to_string(),
            }),
            pick_by_usage: true,
            ..LlmBackendSettings::default()
        };

        let response = default_status(&settings, Some(LlmBackendKind::TokenAccount), None);

        assert_eq!(response.active.as_deref(), Some("token_account"));
        assert_eq!(response.selected.as_deref(), Some("anthropic"));
        assert!(!response.applies_next_session);
    }

    /// Two subscriptions are told apart by the accounts they sign in as, and
    /// one with no account configured keeps its generic label.
    #[test]
    fn subscriptions_are_labeled_by_their_accounts() {
        let mut settings = LlmBackendSettings {
            token_account: Some(crate::acp::llm_backend::TokenAccount {
                token_ref: "op://vault/item/token".to_string(),
            }),
            ..LlmBackendSettings::default()
        };
        settings
            .accounts
            .insert("token_account".to_string(), "dev@example.com".to_string());

        let response = status(&settings, None, None);
        let label = |id: &str| {
            response
                .options
                .iter()
                .find(|option| option.id == id)
                .map(|option| option.label.clone())
        };

        assert_eq!(label(ANTHROPIC_ID).as_deref(), Some("Anthropic API"));
        assert_eq!(label(TOKEN_ACCOUNT_ID).as_deref(), Some("dev@example.com"));
        assert_eq!(label(VERTEX_ID).as_deref(), Some("Vertex AI"));
    }

    #[tokio::test]
    async fn credentials_are_not_probed_until_vertex_is_in_play() {
        assert!(google_cloud_status(&LlmBackendSettings::default())
            .await
            .is_none());
    }
}
