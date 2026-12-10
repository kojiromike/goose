use goose_acp_types::custom_requests::{
    CreateScheduleRequest, CreateScheduleResponse, DeleteScheduleRequest, EmptyResponse,
    InspectRunningJobRequest, InspectRunningJobResponse, KillRunningJobRequest,
    KillRunningJobResponse, ListScheduleSessionsRequest, ListScheduleSessionsResponse,
    ListSchedulesRequest, ListSchedulesResponse, PauseScheduleRequest, RunScheduleNowRequest,
    RunScheduleNowResponse, RunScheduleNowStatus, ScheduledJobDto, UnpauseScheduleRequest,
    UpdateScheduleRequest, UpdateScheduleResponse,
};

use super::{build_session_info, AcpConnection, ResultExt};
use crate::recipe::validate_recipe::validate_recipe_template_from_content;
use crate::recipe::Recipe;
use crate::scheduler::{
    read_schedule_recipe_summary, ScheduledJob, SchedulerError, ValidatedScheduleRecipe,
};
use crate::scheduler_trait::SchedulerTrait;
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn validate_schedule_id(id: &str) -> Result<(), agent_client_protocol::Error> {
    let is_valid = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ');

    if !is_valid {
        return Err(agent_client_protocol::Error::invalid_params().data(
            "Schedule name must use only alphanumeric characters, hyphens, underscores, or spaces",
        ));
    }

    Ok(())
}

fn validate_schedule_recipe(recipe: &Recipe) -> Result<String, agent_client_protocol::Error> {
    let recipe_yaml = recipe
        .to_yaml()
        .map_err(|e| agent_client_protocol::Error::invalid_params().data(e.to_string()))?;

    validate_recipe_template_from_content(&recipe_yaml, None)
        .map_err(|e| agent_client_protocol::Error::invalid_params().data(e.to_string()))?;

    Ok(recipe_yaml)
}

/// A one-time job set this far in the past is more likely a typo than a request to run now.
const RUN_AT_PAST_GRACE: chrono::TimeDelta = chrono::TimeDelta::minutes(5);

fn parse_schedule_timing(
    cron: Option<String>,
    run_at: Option<String>,
) -> Result<(String, Option<DateTime<Utc>>), agent_client_protocol::Error> {
    let cron = cron.filter(|cron| !cron.trim().is_empty());
    let run_at = run_at.filter(|run_at| !run_at.trim().is_empty());
    match (cron, run_at) {
        (Some(cron), None) => Ok((cron, None)),
        (None, Some(run_at)) => {
            let run_at = DateTime::parse_from_rfc3339(run_at.trim())
                .map_err(|e| {
                    agent_client_protocol::Error::invalid_params()
                        .data(format!("runAt must be an RFC 3339 time: {e}"))
                })?
                .with_timezone(&Utc);
            if run_at < Utc::now() - RUN_AT_PAST_GRACE {
                return Err(agent_client_protocol::Error::invalid_params()
                    .data(format!("runAt {} is in the past", run_at.to_rfc3339())));
            }
            Ok((String::new(), Some(run_at)))
        }
        _ => Err(agent_client_protocol::Error::invalid_params()
            .data("Set exactly one of cron and runAt")),
    }
}

fn parse_working_dir(
    working_dir: Option<String>,
) -> Result<Option<PathBuf>, agent_client_protocol::Error> {
    let Some(working_dir) = working_dir.filter(|dir| !dir.trim().is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(working_dir.trim());
    if !path.is_absolute() {
        return Err(agent_client_protocol::Error::invalid_params().data(format!(
            "workingDir {} must be an absolute path",
            path.display()
        )));
    }
    if !path.is_dir() {
        return Err(agent_client_protocol::Error::invalid_params()
            .data(format!("workingDir {} is not a directory", path.display())));
    }
    Ok(Some(path))
}

/// Checks that a job's target session exists. Such a job runs in that session, so it takes
/// no directory of its own.
async fn parse_target_session(
    connection: &AcpConnection,
    session_id: Option<String>,
    working_dir: &Option<PathBuf>,
) -> Result<Option<String>, agent_client_protocol::Error> {
    let Some(session_id) = session_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    if working_dir.is_some() {
        return Err(agent_client_protocol::Error::invalid_params().data(
            "Set at most one of sessionId and workingDir; the session has its own directory",
        ));
    }
    connection
        .services
        .session_manager
        .get_session(&session_id, false)
        .await
        .map_err(|_| agent_client_protocol::Error::resource_not_found(Some(session_id.clone())))?;
    Ok(Some(session_id))
}

fn schedule_not_found_or_internal(error: SchedulerError) -> agent_client_protocol::Error {
    match error {
        SchedulerError::JobNotFound(id) => {
            agent_client_protocol::Error::resource_not_found(Some(id))
        }
        error => agent_client_protocol::Error::internal_error().data(error.to_string()),
    }
}

fn create_schedule_error(error: SchedulerError) -> agent_client_protocol::Error {
    match error {
        SchedulerError::CronParseError(message) => agent_client_protocol::Error::invalid_params()
            .data(format!("Invalid cron expression: {message}")),
        SchedulerError::RecipeLoadError(message) => agent_client_protocol::Error::invalid_params()
            .data(format!("Recipe load error: {message}")),
        SchedulerError::JobIdExists(id) => agent_client_protocol::Error::invalid_params()
            .data(format!("Job ID already exists: {id}")),
        error => agent_client_protocol::Error::internal_error()
            .data(format!("Error creating schedule: {error}")),
    }
}

fn schedule_state_error(error: SchedulerError) -> agent_client_protocol::Error {
    match error {
        SchedulerError::JobNotFound(id) => {
            agent_client_protocol::Error::resource_not_found(Some(id))
        }
        SchedulerError::AnyhowError(error) => {
            agent_client_protocol::Error::invalid_params().data(error.to_string())
        }
        error => agent_client_protocol::Error::internal_error().data(error.to_string()),
    }
}

fn update_schedule_error(error: SchedulerError) -> agent_client_protocol::Error {
    match error {
        SchedulerError::JobNotFound(id) => {
            agent_client_protocol::Error::resource_not_found(Some(id))
        }
        SchedulerError::AnyhowError(error) => {
            agent_client_protocol::Error::invalid_params().data(error.to_string())
        }
        SchedulerError::CronParseError(message) => agent_client_protocol::Error::invalid_params()
            .data(format!("Invalid cron expression: {message}")),
        error => agent_client_protocol::Error::internal_error().data(error.to_string()),
    }
}

fn run_schedule_now_error(
    error: SchedulerError,
) -> Result<RunScheduleNowResponse, agent_client_protocol::Error> {
    match error {
        SchedulerError::JobNotFound(id) => {
            Err(agent_client_protocol::Error::resource_not_found(Some(id)))
        }
        SchedulerError::AnyhowError(error)
            if error.to_string().contains("was successfully cancelled") =>
        {
            Ok(RunScheduleNowResponse {
                status: RunScheduleNowStatus::Cancelled,
                session_id: None,
            })
        }
        error => Err(agent_client_protocol::Error::internal_error()
            .data(format!("Error running schedule: {error}"))),
    }
}

fn scheduled_job_to_dto(job: ScheduledJob) -> ScheduledJobDto {
    let summary = read_schedule_recipe_summary(Path::new(&job.source)).unwrap_or_default();
    ScheduledJobDto {
        id: job.id,
        source: job.source,
        cron: job.cron,
        run_at: job.run_at.map(|value| value.to_rfc3339()),
        last_run: job.last_run.map(|value| value.to_rfc3339()),
        currently_running: job.currently_running,
        paused: job.paused,
        current_session_id: job.current_session_id,
        job_start_time: job.process_start_time.map(|value| value.to_rfc3339()),
        working_dir: job
            .working_dir
            .map(|dir| dir.to_string_lossy().into_owned()),
        session_id: job.session_id,
        title: summary.title,
        description: summary.description,
        prompt: summary.prompt,
    }
}

impl AcpConnection {
    pub(super) fn require_scheduler(
        &self,
    ) -> Result<Arc<dyn SchedulerTrait>, agent_client_protocol::Error> {
        self.services.scheduler.clone().ok_or_else(|| {
            agent_client_protocol::Error::method_not_found()
                .data("Scheduled recipe execution is not enabled")
        })
    }

    pub(super) async fn on_list_schedules(
        &self,
        _req: ListSchedulesRequest,
    ) -> Result<ListSchedulesResponse, agent_client_protocol::Error> {
        let jobs = self
            .require_scheduler()?
            .list_scheduled_jobs()
            .await
            .into_iter()
            .map(scheduled_job_to_dto)
            .collect();

        Ok(ListSchedulesResponse { jobs })
    }

    pub(super) async fn on_list_schedule_sessions(
        &self,
        req: ListScheduleSessionsRequest,
    ) -> Result<ListScheduleSessionsResponse, agent_client_protocol::Error> {
        let active_run_ids = self.active_run_session_ids();
        let sessions = self
            .require_scheduler()?
            .sessions(&req.schedule_id, req.limit)
            .await
            .internal_err_ctx("Failed to fetch schedule sessions")?
            .into_iter()
            .map(|(_, session)| {
                let active_run = active_run_ids.contains(&session.id);
                build_session_info(session, active_run)
            })
            .collect();

        Ok(ListScheduleSessionsResponse { sessions })
    }

    pub(super) async fn on_create_schedule(
        &self,
        req: CreateScheduleRequest,
    ) -> Result<CreateScheduleResponse, agent_client_protocol::Error> {
        let scheduler = self.require_scheduler()?;
        let id = req.id.trim().to_string();
        validate_schedule_id(&id)?;
        let (cron, run_at) = parse_schedule_timing(req.cron, req.run_at)?;
        let working_dir = parse_working_dir(req.working_dir)?;
        let session_id = parse_target_session(self, req.session_id, &working_dir).await?;

        let recipe = Recipe::try_from(req.recipe).map_err(|e| {
            agent_client_protocol::Error::invalid_params().data(format!("recipe: {e}"))
        })?;

        if recipe.check_for_security_warnings() {
            return Err(agent_client_protocol::Error::invalid_params().data(
                "This recipe contains hidden characters that could be malicious. Please remove them before trying to save.",
            ));
        }
        let yaml_content = validate_schedule_recipe(&recipe)?;
        let recipe_source = format!("{id}.yaml");

        let job = ScheduledJob {
            id: id.clone(),
            source: recipe_source.clone(),
            cron,
            run_at,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir,
        };

        scheduler
            .add_scheduled_job_with_recipe(
                job,
                ValidatedScheduleRecipe::new(yaml_content.into_bytes(), recipe_source.into()),
            )
            .await
            .map_err(create_schedule_error)?;

        let job = scheduler
            .list_scheduled_jobs()
            .await
            .into_iter()
            .find(|job| job.id == id)
            .ok_or_else(|| {
                agent_client_protocol::Error::internal_error()
                    .data("Schedule not found after creation")
            })?;

        Ok(CreateScheduleResponse {
            job: scheduled_job_to_dto(job),
        })
    }

    pub(super) async fn on_delete_schedule(
        &self,
        req: DeleteScheduleRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        self.require_scheduler()?
            .remove_scheduled_job(&req.schedule_id, false)
            .await
            .map_err(schedule_not_found_or_internal)?;

        Ok(EmptyResponse {})
    }

    pub(super) async fn on_pause_schedule(
        &self,
        req: PauseScheduleRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        self.require_scheduler()?
            .pause_schedule(&req.schedule_id)
            .await
            .map_err(schedule_state_error)?;

        Ok(EmptyResponse {})
    }

    pub(super) async fn on_unpause_schedule(
        &self,
        req: UnpauseScheduleRequest,
    ) -> Result<EmptyResponse, agent_client_protocol::Error> {
        self.require_scheduler()?
            .unpause_schedule(&req.schedule_id)
            .await
            .map_err(schedule_not_found_or_internal)?;

        Ok(EmptyResponse {})
    }

    pub(super) async fn on_update_schedule(
        &self,
        req: UpdateScheduleRequest,
    ) -> Result<UpdateScheduleResponse, agent_client_protocol::Error> {
        let schedule_id = req.schedule_id;
        let cron = req.cron;
        let scheduler = self.require_scheduler()?;
        scheduler
            .update_schedule(&schedule_id, cron)
            .await
            .map_err(update_schedule_error)?;

        let job = scheduler
            .list_scheduled_jobs()
            .await
            .into_iter()
            .find(|job| job.id == schedule_id)
            .ok_or_else(|| {
                agent_client_protocol::Error::internal_error()
                    .data("Schedule not found after update")
            })?;

        Ok(UpdateScheduleResponse {
            job: scheduled_job_to_dto(job),
        })
    }

    pub(super) async fn on_run_schedule_now(
        &self,
        req: RunScheduleNowRequest,
    ) -> Result<RunScheduleNowResponse, agent_client_protocol::Error> {
        match self.require_scheduler()?.run_now(&req.schedule_id).await {
            Ok(session_id) => Ok(RunScheduleNowResponse {
                status: RunScheduleNowStatus::Completed,
                session_id: Some(session_id),
            }),
            Err(error) => run_schedule_now_error(error),
        }
    }

    pub(super) async fn on_kill_running_job(
        &self,
        req: KillRunningJobRequest,
    ) -> Result<KillRunningJobResponse, agent_client_protocol::Error> {
        self.require_scheduler()?
            .kill_running_job(&req.job_id)
            .await
            .map_err(schedule_state_error)?;

        Ok(KillRunningJobResponse {
            message: format!("Successfully killed running job '{}'", req.job_id),
        })
    }

    pub(super) async fn on_inspect_running_job(
        &self,
        req: InspectRunningJobRequest,
    ) -> Result<InspectRunningJobResponse, agent_client_protocol::Error> {
        let job = self
            .require_scheduler()?
            .list_scheduled_jobs()
            .await
            .into_iter()
            .find(|job| job.id == req.job_id)
            .ok_or_else(|| agent_client_protocol::Error::resource_not_found(Some(req.job_id)))?;

        if !job.currently_running {
            return Ok(InspectRunningJobResponse::default());
        }

        let running_duration_seconds = job.process_start_time.map(|start_time| {
            chrono::Utc::now()
                .signed_duration_since(start_time)
                .num_seconds()
        });

        Ok(InspectRunningJobResponse {
            running: true,
            session_id: job.current_session_id,
            job_start_time: job.process_start_time.map(|value| value.to_rfc3339()),
            running_duration_seconds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::server::AcpBuiltinSelection;
    use crate::acp::server_factory::{AcpServer, AcpServerFactoryConfig};
    use crate::agents::GoosePlatform;
    use crate::scheduler::get_default_scheduled_recipes_dir;
    use goose_acp_types::custom_requests::{ListRecipesRequest, ScheduleRecipeRequest};
    use serial_test::serial;

    fn assert_scheduler_disabled(error: agent_client_protocol::Error) {
        assert_eq!(
            error.code,
            agent_client_protocol::Error::method_not_found().code
        );
        assert_eq!(
            error.data.as_ref().and_then(serde_json::Value::as_str),
            Some("Scheduled recipe execution is not enabled")
        );
    }

    #[test]
    fn schedule_timing_takes_exactly_one_of_cron_and_run_at() {
        let cron = Some("0 0 9 * * *".to_string());
        let run_at = Some((chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339());

        assert_eq!(
            parse_schedule_timing(cron.clone(), None).unwrap(),
            ("0 0 9 * * *".to_string(), None)
        );
        let (cron_for_once, once) = parse_schedule_timing(None, run_at.clone()).unwrap();
        assert!(cron_for_once.is_empty());
        assert!(once.is_some());

        for (cron, run_at) in [
            (cron.clone(), run_at.clone()),
            (None, None),
            (Some(" ".to_string()), None),
        ] {
            let error = parse_schedule_timing(cron, run_at).unwrap_err();
            assert_eq!(
                error.code,
                agent_client_protocol::Error::invalid_params().code
            );
        }
    }

    #[test]
    fn schedule_timing_rejects_unparseable_and_past_run_at() {
        let past = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        for run_at in ["tomorrow at nine", "2026-12-07 09:00", past.as_str()] {
            let error = parse_schedule_timing(None, Some(run_at.to_string())).unwrap_err();
            assert_eq!(
                error.code,
                agent_client_protocol::Error::invalid_params().code,
                "{run_at}"
            );
        }
        let offset = "2999-12-07T09:00:00-05:00".to_string();
        let (_, run_at) = parse_schedule_timing(None, Some(offset)).unwrap();
        assert_eq!(run_at.unwrap().to_rfc3339(), "2999-12-07T14:00:00+00:00");
    }

    #[cfg(feature = "scheduler")]
    fn create_schedule_request(id: &str, prompt: &str) -> CreateScheduleRequest {
        let recipe = Recipe::builder()
            .title(format!("{id} recipe"))
            .description("Schedule overwrite regression test")
            .prompt(prompt)
            .build()
            .unwrap();

        CreateScheduleRequest {
            id: id.to_string(),
            recipe: recipe.try_into().unwrap(),
            cron: Some("0 0 0 * * *".to_string()),
            run_at: None,
            working_dir: None,
            session_id: None,
        }
    }

    #[cfg(feature = "scheduler")]
    #[tokio::test]
    #[serial]
    async fn duplicate_schedule_does_not_overwrite_existing_recipe() {
        let root = tempfile::tempdir().unwrap();
        let _guard = env_lock::lock_env([
            ("GOOSE_DISABLE_KEYRING", Some("true")),
            ("GOOSE_PATH_ROOT", root.path().to_str()),
        ]);
        let server = AcpServer::new(AcpServerFactoryConfig {
            builtins: AcpBuiltinSelection::default(),
            config_dir: root.path().join("config"),
            goose_platform: GoosePlatform::GooseCli,
            additional_source_roots: Vec::new(),
            session_cwd: None,
            enable_scheduler: true,
        });
        let connection = server.create_connection().await.unwrap();

        let created = connection
            .on_create_schedule(create_schedule_request("nightly", "original prompt"))
            .await
            .unwrap();
        let recipe_path = created.job.source;
        let original_recipe = std::fs::read(&recipe_path).unwrap();

        let error = connection
            .on_create_schedule(create_schedule_request("nightly", "replacement prompt"))
            .await
            .expect_err("duplicate schedule must be rejected");

        assert_eq!(
            error.code,
            agent_client_protocol::Error::invalid_params().code
        );
        assert_eq!(std::fs::read(recipe_path).unwrap(), original_recipe);
    }

    #[cfg(feature = "scheduler")]
    #[tokio::test]
    #[serial]
    async fn schedule_for_a_session_needs_that_session_and_no_working_dir() {
        let root = tempfile::tempdir().unwrap();
        let _guard = env_lock::lock_env([
            ("GOOSE_DISABLE_KEYRING", Some("true")),
            ("GOOSE_PATH_ROOT", root.path().to_str()),
        ]);
        let server = AcpServer::new(AcpServerFactoryConfig {
            builtins: AcpBuiltinSelection::default(),
            config_dir: root.path().join("config"),
            goose_platform: GoosePlatform::GooseCli,
            additional_source_roots: Vec::new(),
            session_cwd: None,
            enable_scheduler: true,
        });
        let connection = server.create_connection().await.unwrap();
        let chat = connection
            .services
            .session_manager
            .create_session(
                root.path().to_path_buf(),
                "chat".to_string(),
                crate::session::session_manager::SessionType::User,
                crate::config::GooseMode::Auto,
            )
            .await
            .unwrap();
        let request =
            |id: &str, session_id: &str, working_dir: Option<String>| CreateScheduleRequest {
                session_id: Some(session_id.to_string()),
                working_dir,
                ..create_schedule_request(id, "check the build")
            };

        let missing = connection
            .on_create_schedule(request("missing", "no-such-session", None))
            .await
            .expect_err("an unknown session must be rejected");
        assert_eq!(
            missing.code,
            agent_client_protocol::Error::resource_not_found(None).code
        );

        let with_dir = connection
            .on_create_schedule(request(
                "with-dir",
                &chat.id,
                Some(root.path().to_string_lossy().into_owned()),
            ))
            .await
            .expect_err("a session job takes no working directory");
        assert_eq!(
            with_dir.code,
            agent_client_protocol::Error::invalid_params().code
        );

        let created = connection
            .on_create_schedule(request("wake", &chat.id, None))
            .await
            .unwrap();
        assert_eq!(created.job.session_id, Some(chat.id));
    }

    #[cfg(feature = "scheduler")]
    #[tokio::test]
    #[serial]
    async fn create_schedule_with_run_at_lists_a_one_time_job() {
        let root = tempfile::tempdir().unwrap();
        let _guard = env_lock::lock_env([
            ("GOOSE_DISABLE_KEYRING", Some("true")),
            ("GOOSE_PATH_ROOT", root.path().to_str()),
        ]);
        let server = AcpServer::new(AcpServerFactoryConfig {
            builtins: AcpBuiltinSelection::default(),
            config_dir: root.path().join("config"),
            goose_platform: GoosePlatform::GooseCli,
            additional_source_roots: Vec::new(),
            session_cwd: None,
            enable_scheduler: true,
        });
        let connection = server.create_connection().await.unwrap();
        let mut request = create_schedule_request("pickup", "pick up the work");
        request.cron = None;
        request.run_at = Some("2999-12-07T09:00:00-05:00".to_string());
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        request.working_dir = Some(project.to_string_lossy().into_owned());

        let created = connection.on_create_schedule(request).await.unwrap();

        assert_eq!(created.job.cron, "");
        assert_eq!(
            created.job.run_at.as_deref(),
            Some("2999-12-07T14:00:00+00:00")
        );
        let listed = connection
            .on_list_schedules(ListSchedulesRequest {})
            .await
            .unwrap();
        assert_eq!(listed.jobs[0].run_at, created.job.run_at);
        assert_eq!(
            listed.jobs[0].working_dir.as_deref(),
            project.to_str(),
            "the job keeps the directory it was created with"
        );
    }

    #[test]
    fn working_dir_must_be_an_existing_absolute_directory() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(parse_working_dir(None).unwrap(), None);
        assert_eq!(parse_working_dir(Some("  ".to_string())).unwrap(), None);
        assert_eq!(
            parse_working_dir(Some(root.path().to_string_lossy().into_owned())).unwrap(),
            Some(root.path().to_path_buf())
        );
        let file = root.path().join("file");
        std::fs::write(&file, "").unwrap();
        for dir in [
            "relative/dir".to_string(),
            root.path().join("missing").to_string_lossy().into_owned(),
            file.to_string_lossy().into_owned(),
        ] {
            let error = parse_working_dir(Some(dir.clone())).unwrap_err();
            assert_eq!(
                error.code,
                agent_client_protocol::Error::invalid_params().code,
                "{dir}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn disabled_scheduler_rejects_schedule_operations_without_recipe_writes() {
        let root = tempfile::tempdir().unwrap();
        let _guard = env_lock::lock_env([
            ("GOOSE_DISABLE_KEYRING", Some("true")),
            ("GOOSE_PATH_ROOT", root.path().to_str()),
        ]);
        let server = AcpServer::new(AcpServerFactoryConfig {
            builtins: AcpBuiltinSelection::default(),
            config_dir: root.path().join("config"),
            goose_platform: GoosePlatform::GooseCli,
            additional_source_roots: Vec::new(),
            session_cwd: None,
            enable_scheduler: false,
        });
        let connection = server.create_connection().await.unwrap();

        let list_error = connection
            .on_list_schedules(ListSchedulesRequest {})
            .await
            .expect_err("schedule listing must be unsupported");
        assert_scheduler_disabled(list_error);

        connection
            .on_list_recipes(ListRecipesRequest {})
            .await
            .expect("recipe listing must remain available");

        let create_error = connection
            .on_create_schedule(CreateScheduleRequest {
                id: "nightly".to_string(),
                recipe: Default::default(),
                cron: Some("0 0 0 * * *".to_string()),
                run_at: None,
                working_dir: None,
                session_id: None,
            })
            .await
            .expect_err("schedule creation must be unsupported");
        assert_scheduler_disabled(create_error);
        assert!(!get_default_scheduled_recipes_dir()
            .unwrap()
            .join("nightly.yaml")
            .exists());

        let schedule_recipe_error = connection
            .on_schedule_recipe(ScheduleRecipeRequest {
                id: "missing-recipe".to_string(),
                cron_schedule: Some("0 0 0 * * *".to_string()),
            })
            .await
            .expect_err("recipe scheduling must be unsupported");
        assert_scheduler_disabled(schedule_recipe_error);
    }
}
