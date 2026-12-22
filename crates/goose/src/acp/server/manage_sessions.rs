use super::*;
use crate::session::raised_hands;

impl AcpConnection {
    pub(super) async fn on_update_working_dir(
        &self,
        req: UpdateWorkingDirRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        let working_dir = req.working_dir.trim().to_string();
        if working_dir.is_empty() {
            return Err(agent_client_protocol::Error::invalid_params()
                .data("working directory cannot be empty"));
        }
        let path = std::path::PathBuf::from(&working_dir);
        validate_absolute_cwd(&path)?;
        let session_id = &req.session_id;

        let session = self
            .services
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|_| {
                agent_client_protocol::Error::resource_not_found(Some(session_id.to_string()))
                    .data(format!("Session not found: {}", session_id))
            })?;

        self.open_session(session_id).await?;
        self.services
            .session_manager
            .update(&session.id)
            .working_dir(path)
            .apply()
            .await
            .internal_err_ctx("Failed to update working directory")?;

        let session = self
            .services
            .session_manager
            .get_session(session_id, false)
            .await
            .internal_err_ctx("Failed to reload session")?;
        self.services.providers.release(&session.id);
        self.services
            .restore_provider_from_session(&session)
            .await
            .internal_err_ctx("Failed to refresh provider from session")?;

        Ok(EmptyResponse {})
    }

    pub(super) async fn on_set_session_system_prompt(
        &self,
        req: SetSessionSystemPromptRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        let session_id = req.session_id.trim();
        if session_id.is_empty() {
            return Err(
                agent_client_protocol::Error::invalid_params().data("sessionId cannot be empty")
            );
        }

        let text = Some(req.text).filter(|text| !text.trim().is_empty());
        match req.mode {
            SessionSystemPromptMode::Set => self
                .services
                .session_manager
                .update(session_id)
                .system_prompt_override(text)
                .apply()
                .await
                .internal_err()?,
            SessionSystemPromptMode::Append => {
                let key = req
                    .key
                    .as_deref()
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .ok_or_else(|| {
                        agent_client_protocol::Error::invalid_params()
                            .data("key cannot be empty for append mode")
                    })?;
                self.services
                    .session_manager
                    .set_system_prompt_extra(session_id, key, text)
                    .await
                    .internal_err()?
            }
        }

        Ok(EmptyResponse {})
    }

    pub(super) async fn on_delete_session(
        &self,
        req: DeleteSessionRequest,
    ) -> Result<DeleteSessionResponse, agent_client_protocol::Error> {
        let session_id = req.session_id.0.to_string();
        self.runs().cancel_agent_run(&session_id);
        self.live_voice.stop_session_interaction(&session_id).await;
        self.services
            .session_manager
            .delete_session(&session_id)
            .await
            .internal_err()?;
        self.services.release_session(&session_id).await;
        raised_hands::lower(&session_id);
        Ok(DeleteSessionResponse::new())
    }

    pub(super) async fn on_export_session(
        &self,
        req: ExportSessionRequest,
    ) -> Result<ExportSessionResponse, agent_client_protocol::Error> {
        let data = match req.format {
            SessionExportFormat::Json => {
                self.services
                    .session_manager
                    .export_session(&req.session_id)
                    .await
            }
            SessionExportFormat::Markdown => {
                self.services
                    .session_manager
                    .export_session_markdown(&req.session_id)
                    .await
            }
        }
        .internal_err()?;
        Ok(ExportSessionResponse { data })
    }

    pub(super) async fn on_import_session(
        &self,
        req: ImportSessionRequest,
    ) -> Result<ImportSessionResponse, agent_client_protocol::Error> {
        let session = self
            .services
            .session_manager
            .import_session(&req.input, None)
            .await
            .internal_err()?;

        let msg_count = session.message_count as u64;

        Ok(ImportSessionResponse {
            session_id: session.id,
            title: Some(session.name),
            updated_at: Some(session.updated_at.to_rfc3339()),
            message_count: msg_count,
        })
    }

    pub(super) async fn on_get_session_info(
        &self,
        req: GetSessionInfoRequest,
    ) -> Result<GetSessionInfoResponse, agent_client_protocol::Error> {
        let session_id = req.session_id.trim();
        if session_id.is_empty() {
            return Err(
                agent_client_protocol::Error::invalid_params().data("sessionId cannot be empty")
            );
        }

        let session = self
            .services
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|_| {
                agent_client_protocol::Error::resource_not_found(Some(session_id.to_string()))
                    .data(format!("Session not found: {}", session_id))
            })?;

        let active_run = self.has_active_run(session_id) || self.run_lock_held(session_id);
        let active_run_id = self.runs().agent_run_id(session_id);
        let status_line = self
            .services
            .session_manager
            .last_status_lines(std::slice::from_ref(&session.id))
            .await
            .internal_err()?
            .remove(&session.id);
        Ok(GetSessionInfoResponse {
            session: build_session_info_with_active_run(
                session,
                active_run,
                status_line.as_deref(),
                self.agent_elsewhere(session_id),
                active_run_id.as_deref(),
            ),
        })
    }

    pub(super) async fn on_truncate_session_conversation(
        &self,
        req: TruncateSessionConversationRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        let session_id = req.session_id.trim();
        if session_id.is_empty() {
            return Err(
                agent_client_protocol::Error::invalid_params().data("sessionId cannot be empty")
            );
        }

        let session = self
            .services
            .session_manager
            .get_session(session_id, true)
            .await
            .internal_err()?;
        let kept: Vec<Message> = session
            .conversation
            .as_ref()
            .map(|conversation| {
                conversation
                    .messages()
                    .iter()
                    .filter(|message| message.created < req.truncate_from)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        // Cut the provider's own copy first: if that fails, the edit fails
        // with goose's copy intact instead of the two disagreeing. The edited
        // prompt goes out next, which would unarchive the chat anyway, and an
        // archived chat has no provider to cut.
        self.unarchive_for_prompt(session_id).await?;
        let provider = self.services.provider(session_id).await.internal_err()?;
        let provider_cut = truncate_provider_context(&provider, &kept).await?;

        self.services
            .session_manager
            .truncate_conversation(session_id, req.truncate_from)
            .await
            .internal_err()?;

        if provider_cut {
            self.record_provider_session(session_id, &provider).await?;
        }
        Ok(EmptyResponse {})
    }

    /// Make the conversation name the provider-side session `provider` is on
    /// now, so the next turn resumes it rather than the one it replaced.
    pub(super) async fn record_provider_session(
        &self,
        session_id: &str,
        provider: &Arc<dyn Provider>,
    ) -> Result<(), agent_client_protocol::Error> {
        let Some(provider_session_id) = provider.provider_session_id() else {
            return Ok(());
        };
        self.services
            .session_manager
            .set_latest_provider_session_id(session_id, provider.get_name(), &provider_session_id)
            .await
            .internal_err()
    }

    pub(super) async fn on_update_session_project(
        &self,
        req: UpdateSessionProjectRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        let session_id = &req.session_id;
        let session_not_found = || {
            agent_client_protocol::Error::resource_not_found(Some(session_id.to_string()))
                .data(format!("Session not found: {session_id}"))
        };
        let updated = self
            .services
            .session_manager
            .update_project_for_session_types(
                session_id,
                req.project_id,
                &ACP_VISIBLE_SESSION_TYPES,
            )
            .await
            .internal_err()?;
        if !updated {
            return Err(session_not_found());
        }
        Ok(EmptyResponse {})
    }

    pub(super) async fn on_rename_session(
        &self,
        req: RenameSessionRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        self.services
            .session_manager
            .update(&req.session_id)
            .user_provided_name(req.title)
            .apply()
            .await
            .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
        self.notify_session_renamed(&req.session_id).await;
        Ok(EmptyResponse {})
    }

    pub(super) async fn on_retitle_session(
        &self,
        req: RetitleSessionRequest,
    ) -> Result<RetitleSessionResponse, agent_client_protocol::Error> {
        let provider = self
            .services
            .provider(&req.session_id)
            .await
            .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
        let title = self
            .services
            .session_manager
            .retitle(&req.session_id, provider)
            .await
            .map_err(|e| agent_client_protocol::Error::internal_error().data(e.to_string()))?;
        self.notify_session_renamed(&req.session_id).await;
        Ok(RetitleSessionResponse { title })
    }

    /// Mirror the generated-name notifier (`spawn_session_name_update_notifier`)
    /// so clients refresh session lists after a user-initiated rename.
    async fn notify_session_renamed(&self, session_id: &str) {
        let Some(cx) = self.client_cx.get() else {
            return;
        };
        let session = match self
            .services
            .session_manager
            .get_session(session_id, false)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                warn!(
                    session_id = %session_id,
                    error = %error,
                    "Failed to reload session after rename"
                );
                return;
            }
        };
        let mut meta = serde_json::Map::new();
        meta.insert(
            "messageCount".to_string(),
            serde_json::Value::Number(session.message_count.into()),
        );
        meta.insert(
            "userSetName".to_string(),
            serde_json::Value::Bool(session.user_set_name),
        );
        let notification = SessionNotification::new(
            SessionId::new(session_id.to_string()),
            SessionUpdate::SessionInfoUpdate(
                SessionInfoUpdate::new()
                    .title(session.name)
                    .updated_at(session.updated_at.to_rfc3339())
                    .meta(meta),
            ),
        );
        if let Err(error) = cx.send_notification(notification) {
            warn!(
                session_id = %session_id,
                error = %error,
                "Failed to send session rename notification"
            );
        }
    }

    pub(super) async fn on_archive_session(
        &self,
        req: ArchiveSessionRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        // Archiving releases the session, which cancels an in-flight prompt run.
        // Client-side gating cannot see runs owned by other windows sharing this
        // server, so refuse here too.
        if self.runs().agent_run_id(&req.session_id).is_some() {
            return Err(agent_client_protocol::Error::invalid_params()
                .data("cannot archive a session while it has an active prompt run"));
        }
        self.services
            .session_manager
            .update(&req.session_id)
            .archived_at(Some(chrono::Utc::now()))
            .apply()
            .await
            .internal_err()?;
        self.services.release_session(&req.session_id).await;
        // A hand left up would blink again the moment the chat is unarchived.
        raised_hands::lower(&req.session_id);
        Ok(EmptyResponse {})
    }

    pub(super) async fn on_unarchive_session(
        &self,
        req: UnarchiveSessionRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        self.services
            .session_manager
            .update(&req.session_id)
            .archived_at(None)
            .apply()
            .await
            .internal_err()?;
        Ok(EmptyResponse {})
    }
}
