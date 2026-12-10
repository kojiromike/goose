use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Weak};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::{DateTime, Local, Utc};
use tokio::sync::Mutex;
use tokio_cron_scheduler::{job::JobId, Job, JobScheduler as TokioJobScheduler};
use tokio_util::sync::CancellationToken;

use crate::agents::platform_extensions::SessionDriver;
use crate::agents::{SessionConfig, StateMachineServices};
use crate::config::{resolve_extensions_for_new_session, Config, GooseMode};
use crate::conversation::message::Message;
use crate::model_config::resolve_provider_and_model_config;
#[cfg(feature = "telemetry")]
use crate::posthog;
use crate::recipe::build_recipe::build_recipe_from_template;
use crate::recipe::validate_recipe::{
    recipe_file_format, validate_recipe_for_scheduling, SchedulerRecipeError,
};
use crate::recipe::Recipe;
use crate::scheduler_trait::SchedulerTrait;
use crate::session::session_manager::SessionType;
use crate::session::{Session, SessionManager};

type RunningTasksMap = HashMap<String, CancellationToken>;
type JobsMap = HashMap<String, (JobId, ScheduledJob)>;

use super::*;

fn read_validated_schedule_recipe(source_path: &Path) -> Result<Vec<u8>, SchedulerError> {
    let mut source = open_regular_schedule_recipe(source_path).map_err(|error| {
        SchedulerError::RecipeLoadError(format!("Cannot read recipe file: {error}"))
    })?;
    let metadata = source.metadata().map_err(|error| {
        SchedulerError::RecipeLoadError(format!("Cannot inspect recipe file: {error}"))
    })?;
    if metadata.len() > MAX_SCHEDULE_RECIPE_BYTES {
        return Err(SchedulerError::RecipeLoadError(format!(
            "Recipe file exceeds the {MAX_SCHEDULE_RECIPE_BYTES} byte limit"
        )));
    }

    let mut bytes = Vec::new();
    source
        .by_ref()
        .take(MAX_SCHEDULE_RECIPE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            SchedulerError::RecipeLoadError(format!("Cannot read recipe file: {error}"))
        })?;
    if bytes.len() as u64 > MAX_SCHEDULE_RECIPE_BYTES {
        return Err(SchedulerError::RecipeLoadError(format!(
            "Recipe file exceeds the {MAX_SCHEDULE_RECIPE_BYTES} byte limit"
        )));
    }

    let format = recipe_file_format(source_path);
    let content = std::str::from_utf8(&bytes).map_err(|_| {
        SchedulerError::RecipeLoadError(SchedulerRecipeError::GenericParse(format).to_string())
    })?;
    let recipe_dir = source_path
        .parent()
        .map(|path| path.to_string_lossy().into_owned());
    validate_recipe_for_scheduling(content, recipe_dir, format)
        .map_err(|error| SchedulerError::RecipeLoadError(error.to_string()))?;

    Ok(bytes)
}

async fn persist_jobs(
    storage_path: &Path,
    jobs: &Arc<Mutex<JobsMap>>,
) -> Result<(), SchedulerError> {
    let jobs_guard = jobs.lock().await;
    let list: Vec<ScheduledJob> = jobs_guard.values().map(|(_, j)| j.clone()).collect();
    if let Some(parent) = storage_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_string_pretty(&list)?;
    fs::write(storage_path, data)?;
    Ok(())
}

fn next_run_order(a: &Option<DateTime<Utc>>, b: &Option<DateTime<Utc>>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.cmp(b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn clear_running_state(job: &mut ScheduledJob) -> bool {
    let changed = job.currently_running
        || job.current_session_id.is_some()
        || job.process_start_time.is_some();
    job.currently_running = false;
    job.current_session_id = None;
    job.process_start_time = None;
    changed
}

fn may_fire(job: &ScheduledJob) -> bool {
    !job.paused && (!job.is_one_time() || (job.last_run.is_none() && !job.currently_running))
}

const ONE_TIME_CLAIM_RETENTION: chrono::TimeDelta = chrono::TimeDelta::days(30);

fn one_time_claims_dir(storage_path: &Path) -> PathBuf {
    storage_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("schedule_claims")
}

fn one_time_claim_path(storage_path: &Path, job: &ScheduledJob) -> Option<PathBuf> {
    let run_at = job.run_at?;
    let safe_id: String = job
        .id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(one_time_claims_dir(storage_path).join(format!("{safe_id}@{}", run_at.timestamp())))
}

/// Every goose process that runs jobs loads the same schedule.json, so in-memory state alone
/// cannot keep two of them from running a one-time job. The first to create its claim file
/// wins. Claims outlive the job so a stale copy of it in another process cannot run it later.
fn claim_one_time_run(storage_path: &Path, job: &ScheduledJob) -> bool {
    let Some(claim_path) = one_time_claim_path(storage_path, job) else {
        return true;
    };
    if let Err(e) = fs::create_dir_all(one_time_claims_dir(storage_path)) {
        tracing::error!("Failed to create schedule claims directory: {}", e);
        return false;
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&claim_path)
    {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => {
            tracing::error!("Failed to claim one-time job '{}': {}", job.id, e);
            false
        }
    }
}

fn one_time_run_was_claimed(storage_path: &Path, job: &ScheduledJob) -> bool {
    one_time_claim_path(storage_path, job).is_some_and(|path| path.exists())
}

fn one_time_job_is_spent(storage_path: &Path, job: &ScheduledJob) -> bool {
    job.is_one_time()
        && (job.last_run.is_some()
            || job.currently_running
            || one_time_run_was_claimed(storage_path, job))
}

fn prune_one_time_claims(storage_path: &Path) {
    let Ok(entries) = fs::read_dir(one_time_claims_dir(storage_path)) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        - ONE_TIME_CLAIM_RETENTION
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);
    for entry in entries.flatten() {
        let is_stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified < cutoff);
        if is_stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn remove_scheduler_owned_recipe(storage_path: &Path, job: &ScheduledJob) {
    let recipes_dir = storage_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("scheduled_recipes");
    let recipe_path = Path::new(&job.source);
    if recipe_path.parent() != Some(recipes_dir.as_path()) {
        return;
    }
    if let Err(e) = fs::remove_file(recipe_path) {
        if e.kind() != io::ErrorKind::NotFound {
            tracing::error!(
                "Failed to remove the recipe copy of job '{}': {}",
                job.id,
                e
            );
        }
    }
}

/// Removes a one-time job that has run, along with the recipe copy the scheduler made for it.
/// Its session stays. Returns the job's scheduler handle so a caller can cancel a timer that
/// has not fired yet.
async fn retire_one_time_job(
    storage_path: &Path,
    jobs: &Arc<Mutex<JobsMap>>,
    job_id: &str,
) -> Option<JobId> {
    let (uuid, job) = jobs.lock().await.remove(job_id)?;
    remove_scheduler_owned_recipe(storage_path, &job);
    Some(uuid)
}

type ServicesCell = Arc<tokio::sync::SetOnce<Weak<StateMachineServices>>>;

pub struct Scheduler {
    tokio_scheduler: TokioJobScheduler,
    jobs: Arc<Mutex<JobsMap>>,
    storage_path: PathBuf,
    running_tasks: Arc<Mutex<RunningTasksMap>>,
    session_manager: Arc<SessionManager>,
    /// Weak because the services hold the scheduler.
    services: ServicesCell,
}

impl Scheduler {
    pub async fn new(
        storage_path: PathBuf,
        session_manager: Arc<SessionManager>,
    ) -> Result<Arc<Self>, SchedulerError> {
        let internal_scheduler = TokioJobScheduler::new()
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;

        let jobs = Arc::new(Mutex::new(HashMap::new()));
        let running_tasks = Arc::new(Mutex::new(HashMap::new()));

        let arc_self = Arc::new(Self {
            tokio_scheduler: internal_scheduler,
            jobs,
            storage_path,
            running_tasks,
            session_manager,
            services: Arc::new(tokio::sync::SetOnce::new()),
        });

        arc_self.load_jobs_from_storage().await;
        arc_self
            .tokio_scheduler
            .start()
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;

        Ok(arc_self)
    }

    fn create_cron_task(&self, job: ScheduledJob) -> Result<Job, SchedulerError> {
        if let Some(run_at) = job.run_at {
            let delay = (run_at - Utc::now()).to_std().unwrap_or_default();
            return Job::new_one_shot_async(delay, self.job_trigger(job))
                .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()));
        }

        let cron_parts: Vec<&str> = job.cron.split_whitespace().collect();
        let cron = match cron_parts.len() {
            5 => {
                tracing::warn!(
                    "Job '{}' has legacy 5-field cron '{}', converting to 6-field",
                    job.id,
                    job.cron
                );
                format!("0 {}", job.cron)
            }
            6 => job.cron.clone(),
            _ => {
                return Err(SchedulerError::CronParseError(format!(
                    "Invalid cron expression '{}': expected 5 or 6 fields, got {}",
                    job.cron,
                    cron_parts.len()
                )));
            }
        };

        let local_tz = Local::now().timezone();

        Job::new_async_tz(&cron, local_tz, self.job_trigger(job))
            .map_err(|e| SchedulerError::CronParseError(e.to_string()))
    }

    fn job_trigger(
        &self,
        job: ScheduledJob,
    ) -> impl FnMut(JobId, TokioJobScheduler) -> Pin<Box<dyn Future<Output = ()> + Send>>
           + Send
           + Sync
           + 'static {
        let jobs_arc = self.jobs.clone();
        let storage_path = self.storage_path.clone();
        let running_tasks_arc = self.running_tasks.clone();
        let services_cell = self.services.clone();

        move |_uuid, _l| {
            tracing::info!("Scheduled task triggered for job '{}'", job.id);
            let task_job_id = job.id.clone();
            let current_jobs_arc = jobs_arc.clone();
            let local_storage_path = storage_path.clone();
            let job_to_execute = job.clone();
            let running_tasks = running_tasks_arc.clone();
            let services_cell = services_cell.clone();

            Box::pin(async move {
                let Some(services) = services_cell.wait().await.upgrade() else {
                    tracing::error!("Job '{}' skipped: goose is shutting down", task_job_id);
                    return;
                };

                let current_time = Utc::now();
                let should_execute = {
                    let mut jobs_guard = current_jobs_arc.lock().await;
                    match jobs_guard.get_mut(&task_job_id) {
                        Some((_, job)) if may_fire(job) => {
                            job.last_run = Some(current_time);
                            job.currently_running = true;
                            job.process_start_time = Some(current_time);
                            true
                        }
                        _ => false,
                    }
                };
                if !should_execute {
                    return;
                }

                if !claim_one_time_run(&local_storage_path, &job_to_execute) {
                    tracing::warn!(
                        "One-time job '{}' already ran in another goose process; dropping it",
                        task_job_id
                    );
                    current_jobs_arc.lock().await.remove(&task_job_id);
                    return;
                }

                if let Err(e) = persist_jobs(&local_storage_path, &current_jobs_arc).await {
                    tracing::error!("Failed to persist job status: {}", e);
                }

                let cancel_token = CancellationToken::new();
                {
                    let mut tasks = running_tasks.lock().await;
                    tasks.insert(task_job_id.clone(), cancel_token.clone());
                }

                let result = execute_job(
                    job_to_execute.clone(),
                    current_jobs_arc.clone(),
                    task_job_id.clone(),
                    cancel_token.clone(),
                    services,
                )
                .await;

                {
                    let mut tasks = running_tasks.lock().await;
                    tasks.remove(&task_job_id);
                }

                if job_to_execute.is_one_time() {
                    retire_one_time_job(&local_storage_path, &current_jobs_arc, &task_job_id).await;
                } else {
                    let mut jobs_guard = current_jobs_arc.lock().await;
                    if let Some((_, job)) = jobs_guard.get_mut(&task_job_id) {
                        clear_running_state(job);
                    }
                }

                if let Err(e) = persist_jobs(&local_storage_path, &current_jobs_arc).await {
                    tracing::error!("Failed to persist job completion: {}", e);
                }

                match result {
                    Ok(_) => tracing::info!("Job '{}' completed", task_job_id),
                    Err(ref e) => {
                        tracing::error!("Job '{}' failed: {}", task_job_id, e);
                        #[cfg(feature = "telemetry")]
                        crate::posthog::emit_error("scheduler_job_failed", &e.to_string());
                    }
                }
            })
        }
    }

    pub async fn add_scheduled_job(
        &self,
        original_job_spec: ScheduledJob,
        make_copy: bool,
    ) -> Result<(), SchedulerError> {
        self.add_scheduled_job_inner(original_job_spec, make_copy, None)
            .await
    }

    pub async fn add_scheduled_job_with_recipe(
        &self,
        original_job_spec: ScheduledJob,
        validated_recipe: ValidatedScheduleRecipe,
    ) -> Result<(), SchedulerError> {
        self.add_scheduled_job_inner(original_job_spec, true, Some(validated_recipe))
            .await
    }

    async fn add_scheduled_job_inner(
        &self,
        original_job_spec: ScheduledJob,
        make_copy: bool,
        validated_recipe: Option<ValidatedScheduleRecipe>,
    ) -> Result<(), SchedulerError> {
        {
            let jobs_guard = self.jobs.lock().await;
            if jobs_guard.contains_key(&original_job_spec.id) {
                return Err(SchedulerError::JobIdExists(original_job_spec.id.clone()));
            }
        }

        let mut stored_job = original_job_spec;
        if stored_job.is_one_time() {
            stored_job.cron.clear();
        }
        if make_copy {
            let (original_recipe_path, recipe_bytes) =
                if let Some(validated_recipe) = validated_recipe {
                    (validated_recipe.source, validated_recipe.bytes)
                } else {
                    let original_recipe_path =
                        Path::new(&stored_job.source).canonicalize().map_err(|e| {
                            SchedulerError::RecipeLoadError(format!(
                                "Recipe file not found: {}: {}",
                                stored_job.source, e
                            ))
                        })?;
                    if !original_recipe_path.is_file() {
                        return Err(SchedulerError::RecipeLoadError(format!(
                            "Recipe file not found: {}",
                            stored_job.source
                        )));
                    }
                    let recipe_bytes = read_validated_schedule_recipe(&original_recipe_path)?;
                    (original_recipe_path, recipe_bytes)
                };

            let scheduled_recipes_dir = self
                .storage_path
                .parent()
                .unwrap_or(Path::new("."))
                .join("scheduled_recipes");
            fs::create_dir_all(&scheduled_recipes_dir)?;
            let original_extension = original_recipe_path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("yaml");

            let destination_filename = format!("{}.{}", stored_job.id, original_extension);
            let destination_recipe_path = scheduled_recipes_dir.join(destination_filename);

            write_schedule_recipe_bytes(&destination_recipe_path, &recipe_bytes)?;
            stored_job.recipe_base_dir = original_recipe_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().into_owned());
            stored_job.source = destination_recipe_path.to_string_lossy().into_owned();
            stored_job.current_session_id = None;
            stored_job.process_start_time = None;
        }

        let cron_task = self.create_cron_task(stored_job.clone())?;

        let job_uuid = self
            .tokio_scheduler
            .add(cron_task)
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;

        {
            let mut jobs_guard = self.jobs.lock().await;
            jobs_guard.insert(stored_job.id.clone(), (job_uuid, stored_job));
        }

        persist_jobs(&self.storage_path, &self.jobs).await?;
        Ok(())
    }

    pub async fn schedule_recipe(
        &self,
        recipe_path: PathBuf,
        cron_schedule: Option<String>,
    ) -> Result<(), SchedulerError> {
        let recipe_path_str = recipe_path.to_string_lossy().to_string();

        let existing_job_id = {
            let jobs_guard = self.jobs.lock().await;
            jobs_guard
                .iter()
                .find(|(_, (_, job))| job.source == recipe_path_str)
                .map(|(id, _)| id.clone())
        };

        match cron_schedule {
            Some(cron) => {
                if let Some(job_id) = existing_job_id {
                    self.update_schedule(&job_id, cron).await
                } else {
                    let job_id = self.generate_unique_job_id(&recipe_path).await;
                    let job = ScheduledJob {
                        id: job_id,
                        source: recipe_path_str,
                        cron,
                        run_at: None,
                        last_run: None,
                        currently_running: false,
                        paused: false,
                        current_session_id: None,
                        session_id: None,
                        process_start_time: None,
                        parameters: vec![],
                        recipe_base_dir: None,
                        working_dir: None,
                    };
                    self.add_scheduled_job(job, false).await
                }
            }
            None => {
                if let Some(job_id) = existing_job_id {
                    self.remove_scheduled_job(&job_id, false).await
                } else {
                    Ok(())
                }
            }
        }
    }

    async fn generate_unique_job_id(&self, path: &Path) -> String {
        let base_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unnamed")
            .to_string();

        let jobs_guard = self.jobs.lock().await;
        let mut id = base_id.clone();
        let mut counter = 1;

        while jobs_guard.contains_key(&id) {
            id = format!("{}_{}", base_id, counter);
            counter += 1;
        }

        id
    }

    async fn load_jobs_from_storage(self: &Arc<Self>) {
        if !self.storage_path.exists() {
            return;
        }
        let data = match fs::read_to_string(&self.storage_path) {
            Ok(data) => data,
            Err(e) => {
                tracing::error!(
                    "Failed to read {}: {}. Starting with empty schedule list.",
                    self.storage_path.display(),
                    e
                );
                return;
            }
        };
        if data.trim().is_empty() {
            return;
        }

        let list: Vec<ScheduledJob> = match serde_json::from_str(&data) {
            Ok(jobs) => jobs,
            Err(e) => {
                tracing::error!(
                    "Failed to parse {}: {}. Starting with empty schedule list.",
                    self.storage_path.display(),
                    e
                );
                return;
            }
        };

        prune_one_time_claims(&self.storage_path);
        let (spent, mut list): (Vec<ScheduledJob>, Vec<ScheduledJob>) = list
            .into_iter()
            .partition(|job| one_time_job_is_spent(&self.storage_path, job));
        for job in &spent {
            tracing::info!("Removing one-time job '{}', which already ran", job.id);
            remove_scheduler_owned_recipe(&self.storage_path, job);
        }

        let mut reset_stale_running_state = !spent.is_empty();
        for job in &mut list {
            reset_stale_running_state |= clear_running_state(job);
        }
        if reset_stale_running_state {
            match serde_json::to_string_pretty(&list) {
                Ok(data) => {
                    if let Err(e) = fs::write(&self.storage_path, data) {
                        tracing::error!("Failed to persist scheduler startup state: {}", e);
                    }
                }
                Err(e) => tracing::error!("Failed to serialize scheduler startup state: {}", e),
            }
        }

        for job_to_load in list {
            if !Path::new(&job_to_load.source).exists() {
                tracing::warn!(
                    "Recipe file {} not found, skipping job '{}'",
                    job_to_load.source,
                    job_to_load.id
                );
                continue;
            }

            let cron_task = match self.create_cron_task(job_to_load.clone()) {
                Ok(task) => task,
                Err(e) => {
                    tracing::error!(
                        "Failed to create cron task for job '{}': {}. Skipping.",
                        job_to_load.id,
                        e
                    );
                    continue;
                }
            };

            let job_uuid = match self.tokio_scheduler.add(cron_task).await {
                Ok(uuid) => uuid,
                Err(e) => {
                    tracing::error!(
                        "Failed to add job '{}' to scheduler: {}. Skipping.",
                        job_to_load.id,
                        e
                    );
                    continue;
                }
            };

            let mut jobs_guard = self.jobs.lock().await;
            jobs_guard.insert(job_to_load.id.clone(), (job_uuid, job_to_load));
        }
    }

    async fn sync_from_storage(&self) {
        if !self.storage_path.exists() {
            return;
        }
        let data = match fs::read_to_string(&self.storage_path) {
            Ok(d) => d,
            Err(_) => return,
        };
        if data.trim().is_empty() {
            return;
        }
        let disk_jobs: Vec<ScheduledJob> = match serde_json::from_str(&data) {
            Ok(jobs) => jobs,
            Err(_) => return,
        };

        let disk_ids: std::collections::HashSet<String> =
            disk_jobs.iter().map(|j| j.id.clone()).collect();

        let (jobs_to_add, jobs_to_remove): (Vec<ScheduledJob>, Vec<(String, JobId)>) = {
            let jobs_guard = self.jobs.lock().await;
            let to_add = disk_jobs
                .into_iter()
                .filter(|j| {
                    !jobs_guard.contains_key(&j.id) && !one_time_job_is_spent(&self.storage_path, j)
                })
                .collect();
            let to_remove = jobs_guard
                .iter()
                .filter(|(id, (_, j))| !disk_ids.contains(*id) && !j.currently_running)
                .map(|(id, (uuid, _))| (id.clone(), *uuid))
                .collect();
            (to_add, to_remove)
        };

        for job in jobs_to_add {
            if !Path::new(&job.source).exists() {
                tracing::warn!(
                    "Skipping sync of job '{}': recipe file not found at {}",
                    job.id,
                    job.source
                );
                continue;
            }
            let cron_task = match self.create_cron_task(job.clone()) {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(
                        "Failed to create cron task for '{}' during sync: {}",
                        job.id,
                        e
                    );
                    continue;
                }
            };
            let uuid = match self.tokio_scheduler.add(cron_task).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::error!("Failed to register job '{}' during sync: {}", job.id, e);
                    continue;
                }
            };
            self.jobs.lock().await.insert(job.id.clone(), (uuid, job));
        }

        for (id, uuid) in jobs_to_remove {
            let _ = self.tokio_scheduler.remove(&uuid).await;
            self.jobs.lock().await.remove(&id);
        }
    }

    pub async fn list_scheduled_jobs(&self) -> Vec<ScheduledJob> {
        self.sync_from_storage().await;
        let entries: Vec<(JobId, ScheduledJob)> =
            self.jobs.lock().await.values().cloned().collect();

        // List jobs in the order they will next run; jobs with no upcoming run go last, by id.
        let mut scheduler = self.tokio_scheduler.clone();
        let mut keyed = Vec::with_capacity(entries.len());
        for (uuid, job) in entries {
            let next_run = match job.run_at {
                Some(run_at) => Some(run_at),
                None => scheduler.next_tick_for_job(uuid).await.ok().flatten(),
            };
            keyed.push((next_run, job));
        }
        keyed.sort_by(|(a_next, a), (b_next, b)| {
            next_run_order(a_next, b_next).then_with(|| a.id.cmp(&b.id))
        });
        keyed.into_iter().map(|(_, job)| job).collect()
    }

    pub async fn remove_scheduled_job(
        &self,
        id: &str,
        remove_recipe: bool,
    ) -> Result<(), SchedulerError> {
        let (job_uuid, job) = {
            let mut jobs_guard = self.jobs.lock().await;
            match jobs_guard.remove(id) {
                Some((uuid, job)) => (uuid, job),
                None => return Err(SchedulerError::JobNotFound(id.to_string())),
            }
        };

        self.tokio_scheduler
            .remove(&job_uuid)
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;

        if remove_recipe {
            let path = Path::new(&job.source);
            if path.exists() {
                fs::remove_file(path)?;
            }
        } else {
            remove_scheduler_owned_recipe(&self.storage_path, &job);
        }

        persist_jobs(&self.storage_path, &self.jobs).await?;
        Ok(())
    }

    pub async fn sessions(
        &self,
        sched_id: &str,
        limit: usize,
    ) -> Result<Vec<(String, Session)>, SchedulerError> {
        let all_sessions = self
            .session_manager
            .list_sessions()
            .await
            .map_err(|e| SchedulerError::StorageError(io::Error::other(e)))?;

        let mut schedule_sessions: Vec<(String, Session)> = all_sessions
            .into_iter()
            .filter(|s| s.schedule_id.as_deref() == Some(sched_id))
            .map(|s| (s.id.clone(), s))
            .collect();

        schedule_sessions.sort_by_key(|(_, session)| std::cmp::Reverse(session.created_at));
        schedule_sessions.truncate(limit);

        Ok(schedule_sessions)
    }

    pub async fn run_now(&self, sched_id: &str) -> Result<String, SchedulerError> {
        let Some(services) = self.services.get().and_then(Weak::upgrade) else {
            return Err(SchedulerError::AnyhowError(anyhow!(
                "No goose services are attached to run the job"
            )));
        };
        let job_to_run = {
            let mut jobs_guard = self.jobs.lock().await;
            match jobs_guard.get_mut(sched_id) {
                Some((_, job)) => {
                    if job.currently_running {
                        return Err(SchedulerError::AnyhowError(anyhow!(
                            "Job '{}' is already running",
                            sched_id
                        )));
                    }
                    let now = Utc::now();
                    job.currently_running = true;
                    job.process_start_time = Some(now);
                    if job.is_one_time() {
                        job.last_run = Some(now);
                    }
                    job.clone()
                }
                None => return Err(SchedulerError::JobNotFound(sched_id.to_string())),
            }
        };

        if !claim_one_time_run(&self.storage_path, &job_to_run) {
            if let Some(uuid) = retire_one_time_job(&self.storage_path, &self.jobs, sched_id).await
            {
                let _ = self.tokio_scheduler.remove(&uuid).await;
            }
            persist_jobs(&self.storage_path, &self.jobs).await?;
            return Err(SchedulerError::AnyhowError(anyhow!(
                "One-time job '{}' already ran",
                sched_id
            )));
        }

        persist_jobs(&self.storage_path, &self.jobs).await?;

        let cancel_token = CancellationToken::new();
        {
            let mut tasks = self.running_tasks.lock().await;
            tasks.insert(sched_id.to_string(), cancel_token.clone());
        }

        let one_time = job_to_run.is_one_time();
        let result = execute_job(
            job_to_run,
            self.jobs.clone(),
            sched_id.to_string(),
            cancel_token.clone(),
            services,
        )
        .await;
        let was_cancelled = cancel_token.is_cancelled();

        {
            let mut tasks = self.running_tasks.lock().await;
            tasks.remove(sched_id);
        }

        if one_time {
            if let Some(uuid) = retire_one_time_job(&self.storage_path, &self.jobs, sched_id).await
            {
                let _ = self.tokio_scheduler.remove(&uuid).await;
            }
        } else {
            let mut jobs_guard = self.jobs.lock().await;
            if let Some((_, job)) = jobs_guard.get_mut(sched_id) {
                clear_running_state(job);
                job.last_run = Some(Utc::now());
            }
        }

        persist_jobs(&self.storage_path, &self.jobs).await?;

        match result {
            _ if was_cancelled => Err(SchedulerError::AnyhowError(anyhow!(
                "Job '{}' was successfully cancelled",
                sched_id
            ))),
            Ok(session_id) => Ok(session_id),
            Err(e) => Err(SchedulerError::AnyhowError(anyhow!(
                "Job '{}' failed: {}",
                sched_id,
                e
            ))),
        }
    }

    pub async fn pause_schedule(&self, sched_id: &str) -> Result<(), SchedulerError> {
        {
            let mut jobs_guard = self.jobs.lock().await;
            match jobs_guard.get_mut(sched_id) {
                Some((_, job)) => {
                    if job.currently_running {
                        return Err(SchedulerError::AnyhowError(anyhow!(
                            "Cannot pause running schedule '{}'",
                            sched_id
                        )));
                    }
                    job.paused = true;
                }
                None => return Err(SchedulerError::JobNotFound(sched_id.to_string())),
            }
        }

        persist_jobs(&self.storage_path, &self.jobs).await
    }

    pub async fn unpause_schedule(&self, sched_id: &str) -> Result<(), SchedulerError> {
        let one_time_job = {
            let mut jobs_guard = self.jobs.lock().await;
            match jobs_guard.get_mut(sched_id) {
                Some((_, job)) => {
                    job.paused = false;
                    job.is_one_time().then(|| job.clone())
                }
                None => return Err(SchedulerError::JobNotFound(sched_id.to_string())),
            }
        };

        // A one-time job whose time came while it was paused has spent its timer, so it gets a
        // new one; if the time has passed, it runs now.
        if let Some(job) = one_time_job {
            if may_fire(&job) {
                self.replace_task(sched_id, job).await?;
            }
        }

        persist_jobs(&self.storage_path, &self.jobs).await
    }

    async fn replace_task(&self, sched_id: &str, job: ScheduledJob) -> Result<(), SchedulerError> {
        let task = self.create_cron_task(job)?;
        let new_uuid = self
            .tokio_scheduler
            .add(task)
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;
        let old_uuid = {
            let mut jobs_guard = self.jobs.lock().await;
            jobs_guard
                .get_mut(sched_id)
                .map(|(uuid, _)| std::mem::replace(uuid, new_uuid))
        };
        if let Some(old_uuid) = old_uuid {
            let _ = self.tokio_scheduler.remove(&old_uuid).await;
        }
        Ok(())
    }

    pub async fn update_schedule(
        &self,
        sched_id: &str,
        new_cron: String,
    ) -> Result<(), SchedulerError> {
        let (old_uuid, cron_task) = {
            let mut jobs_guard = self.jobs.lock().await;
            match jobs_guard.get_mut(sched_id) {
                Some((uuid, job)) => {
                    if job.currently_running {
                        return Err(SchedulerError::AnyhowError(anyhow!(
                            "Cannot update running schedule '{}'",
                            sched_id
                        )));
                    }
                    if new_cron == job.cron {
                        return Ok(());
                    }
                    let mut updated_job = job.clone();
                    updated_job.cron = new_cron.clone();
                    updated_job.run_at = None;
                    let cron_task = self.create_cron_task(updated_job)?;
                    job.cron = new_cron;
                    job.run_at = None;
                    (*uuid, cron_task)
                }
                None => return Err(SchedulerError::JobNotFound(sched_id.to_string())),
            }
        };

        self.tokio_scheduler
            .remove(&old_uuid)
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;

        let new_uuid = self
            .tokio_scheduler
            .add(cron_task)
            .await
            .map_err(|e| SchedulerError::SchedulerInternalError(e.to_string()))?;

        {
            let mut jobs_guard = self.jobs.lock().await;
            if let Some((uuid, _)) = jobs_guard.get_mut(sched_id) {
                *uuid = new_uuid;
            }
        }

        persist_jobs(&self.storage_path, &self.jobs).await
    }

    pub async fn kill_running_job(&self, sched_id: &str) -> Result<(), SchedulerError> {
        {
            let jobs_guard = self.jobs.lock().await;
            match jobs_guard.get(sched_id) {
                Some((_, job)) if !job.currently_running => {
                    return Err(SchedulerError::AnyhowError(anyhow!(
                        "Schedule '{}' is not running",
                        sched_id
                    )));
                }
                None => return Err(SchedulerError::JobNotFound(sched_id.to_string())),
                _ => {}
            }
        }

        let token = {
            let mut tasks = self.running_tasks.lock().await;
            tasks.remove(sched_id)
        };
        if let Some(token) = token {
            token.cancel();
        }

        {
            let mut jobs_guard = self.jobs.lock().await;
            match jobs_guard.get_mut(sched_id) {
                Some((_, job)) => {
                    clear_running_state(job);
                }
                None => return Err(SchedulerError::JobNotFound(sched_id.to_string())),
            }
        }

        persist_jobs(&self.storage_path, &self.jobs).await
    }

    pub async fn get_running_job_info(
        &self,
        sched_id: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>, SchedulerError> {
        let jobs_guard = self.jobs.lock().await;
        match jobs_guard.get(sched_id) {
            Some((_, job)) if job.currently_running => {
                match (&job.current_session_id, &job.process_start_time) {
                    (Some(sid), Some(start)) => Ok(Some((sid.clone(), *start))),
                    _ => Ok(None),
                }
            }
            Some(_) => Ok(None),
            None => Err(SchedulerError::JobNotFound(sched_id.to_string())),
        }
    }
}

/// goose's own working directory is wherever the desktop started it (the last chat's directory),
/// so a scheduled run never inherits it: it uses the job's directory, or else the home directory.
fn job_working_dir(job: &ScheduledJob) -> PathBuf {
    if let Some(dir) = job.working_dir.as_ref() {
        if dir.is_dir() {
            return dir.clone();
        }
        tracing::warn!(
            "Working directory {} of scheduled job '{}' is gone; using the home directory",
            dir.display(),
            job.id
        );
    }
    dirs::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"))
}

#[allow(clippy::too_many_lines)]
async fn execute_job(
    job: ScheduledJob,
    jobs: Arc<Mutex<JobsMap>>,
    job_id: String,
    cancel_token: CancellationToken,
    services: Arc<StateMachineServices>,
) -> Result<String> {
    if job.source.is_empty() {
        return Ok(job.id.to_string());
    }

    let recipe_path = Path::new(&job.source);
    let recipe_content = fs::read_to_string(recipe_path)?;
    // Use the original recipe directory for path resolution so that relative
    // references (sub-recipes, template includes) survive the copy into scheduled_recipes/.
    let recipe_dir_owned;
    let recipe_dir = if let Some(ref base) = job.recipe_base_dir {
        recipe_dir_owned = PathBuf::from(base);
        recipe_dir_owned.as_path()
    } else {
        recipe_path.parent().unwrap_or(Path::new("."))
    };

    let recipe: Recipe = build_recipe_from_template(
        recipe_content,
        recipe_dir,
        job.parameters.clone(),
        None::<fn(&str, &str) -> anyhow::Result<String>>,
    )
    .map_err(|e| anyhow!(e.to_string()))?;

    if let Some(session_id) = job.session_id.as_deref() {
        let prompt = recipe_prompt(&recipe)?;
        return prompt_existing_session(
            &services,
            &jobs,
            &job_id,
            session_id,
            prompt,
            &cancel_token,
        )
        .await;
    }

    let (provider_name, model_config) =
        resolve_provider_and_model_config(Config::global(), None, recipe.settings.as_ref()).await?;
    let model_config = model_config.with_cache_ttl_clamped();

    let working_dir = job_working_dir(&job);
    let session = services
        .session_manager
        .create_session(
            working_dir.clone(),
            format!("Scheduled job: {}", job.id),
            SessionType::Scheduled,
            GooseMode::Auto,
        )
        .await?;
    services.touch_session(&session.id).await;
    let result: Result<String> = async {
        let mut extensions = resolve_extensions_for_new_session(recipe.extensions.as_deref(), None);
        if recipe.extensions.is_none() {
            extensions.extend(crate::plugins::mcp_servers::enabled_plugin_mcp_servers(
                Some(working_dir.as_path()),
            ));
        }
        for ext in &extensions {
            services.enable_extension(&session.id, ext.clone()).await?;
        }

        services
            .switch_provider(&session.id, &provider_name, model_config)
            .await?;
        services
            .update_goose_mode(GooseMode::Auto, &session.id)
            .await?;

        let mut jobs_guard = jobs.lock().await;
        if let Some((_, job_def)) = jobs_guard.get_mut(job_id.as_str()) {
            job_def.current_session_id = Some(session.id.clone());
        }
        drop(jobs_guard);

        let start_time = std::time::Instant::now();

        let recipe_display_name = recipe_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&job.id);
        let recipe_version = recipe.version.clone();

        tracing::info!(
            monotonic_counter.goose.session_starts = 1,
            session_type = "schedule",
            interface = "scheduler",
            interactive = false,
            "Scheduled session started"
        );

        tracing::info!(
            monotonic_counter.goose.recipe_runs = 1,
            recipe_name = %recipe_display_name,
            recipe_version = %recipe_version,
            session_type = "schedule",
            interface = "scheduler",
            "Recipe execution started"
        );

        #[cfg(feature = "telemetry")]
        tokio::spawn(async move {
            let mut props = HashMap::new();
            props.insert(
                "trigger".to_string(),
                serde_json::Value::String("automated".to_string()),
            );
            if let Err(e) = posthog::emit_event("schedule_job_started", props).await {
                tracing::debug!("Failed to send schedule telemetry: {}", e);
            }
        });

        let prompt_text = recipe_prompt(&recipe)?;

        services
            .session_manager
            .update(&session.id)
            .schedule_id(Some(job.id.clone()))
            .recipe(Some(recipe.clone()))
            .apply()
            .await?;

        let max_turns = recipe
            .settings
            .as_ref()
            .and_then(|s| s.max_turns)
            .map(|turns| u32::try_from(turns).unwrap_or(u32::MAX));

        // A client prompt takes no turn limit, so a recipe that sets one runs here.
        let client = services
            .runtime
            .latest_client()
            .filter(|_| max_turns.is_none());
        let stream_error = match client {
            Some(client) => {
                run_through_client(client, &session.id, prompt_text, &cancel_token).await
            }
            None => {
                let session_config = SessionConfig {
                    id: session.id.clone(),
                    schedule_id: Some(job.id.clone()),
                    max_turns,
                };
                run_directly(&services, prompt_text, session_config, &cancel_token).await?
            }
        };

        {
            let session_duration = start_time.elapsed();
            let exit_type = if stream_error { "error" } else { "normal" };
            let (total_tokens, message_count) = services
                .session_manager
                .get_session(&session.id, false)
                .await
                .map(|s| (s.usage.total_tokens.unwrap_or(0), s.message_count))
                .unwrap_or((0, 0));

            tracing::info!(
                monotonic_counter.goose.session_completions = 1,
                session_type = "schedule",
                interface = "scheduler",
                exit_type,
                duration_ms = session_duration.as_millis() as u64,
                total_tokens,
                message_count,
                "Session completed"
            );

            tracing::info!(
                monotonic_counter.goose.session_duration_ms = session_duration.as_millis() as u64,
                session_type = "schedule",
                interface = "scheduler",
                "Session duration"
            );

            if total_tokens > 0 {
                tracing::info!(
                    monotonic_counter.goose.session_tokens = total_tokens,
                    session_type = "schedule",
                    interface = "scheduler",
                    "Session tokens"
                );
            }
        }

        #[cfg(feature = "telemetry")]
        {
            let duration_secs = start_time.elapsed().as_secs();
            tokio::spawn(async move {
                let mut props = HashMap::new();
                props.insert(
                    "trigger".to_string(),
                    serde_json::Value::String("automated".to_string()),
                );
                props.insert(
                    "status".to_string(),
                    serde_json::Value::String("completed".to_string()),
                );
                props.insert(
                    "duration_seconds".to_string(),
                    serde_json::Value::Number(serde_json::Number::from(duration_secs)),
                );
                if let Err(e) = posthog::emit_event("schedule_job_completed", props).await {
                    tracing::debug!("Failed to send schedule telemetry: {}", e);
                }
            });
        }

        Ok(session.id.clone())
    }
    .await;
    services.release_session_if_closed(&session.id).await;
    result
}

fn recipe_prompt(recipe: &Recipe) -> Result<&str> {
    recipe
        .prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            recipe
                .instructions
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
        .ok_or_else(|| anyhow!("Recipe must specify at least one of `instructions` or `prompt`."))
}

const IDLE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Sends the job's prompt into an existing session as its next user turn. The session keeps
/// its provider, extensions, and directory, and is left loaded afterward, like a session the
/// orchestrator messages. A turn running there when the job comes due finishes first.
async fn prompt_existing_session(
    services: &Arc<StateMachineServices>,
    jobs: &Arc<Mutex<JobsMap>>,
    job_id: &str,
    session_id: &str,
    prompt: &str,
    cancel_token: &CancellationToken,
) -> Result<String> {
    services
        .session_manager
        .get_session(session_id, false)
        .await
        .map_err(|e| anyhow!("Session '{session_id}' of scheduled job '{job_id}': {e}"))?;
    if let Some((_, job_def)) = jobs.lock().await.get_mut(job_id) {
        job_def.current_session_id = Some(session_id.to_string());
    }

    loop {
        let Some(client) = idle_client(services, session_id, cancel_token).await else {
            return Ok(session_id.to_string());
        };
        client.announce_session(session_id).await;
        match client
            .prompt(session_id, prompt, cancel_token.clone())
            .await
        {
            Ok(_) => return Ok(session_id.to_string()),
            Err(_) if cancel_token.is_cancelled() => return Ok(session_id.to_string()),
            // The user started a turn between the idle check and this prompt.
            Err(_) if client.is_running(session_id) => continue,
            Err(e) => {
                return Err(anyhow!(
                    "Scheduled turn in session '{session_id}' failed: {e}"
                ))
            }
        }
    }
}

/// Waits for a connected client and for `session_id` to have no turn running, and returns
/// that client, or `None` if the job is cancelled first. The prompt has to go through a
/// client: a turn the scheduler ran itself would not reach the session's window.
async fn idle_client(
    services: &Arc<StateMachineServices>,
    session_id: &str,
    cancel_token: &CancellationToken,
) -> Option<Arc<dyn SessionDriver>> {
    loop {
        if let Some(client) = services.runtime.latest_client() {
            if !client.is_running(session_id) {
                return Some(client);
            }
        }
        tokio::select! {
            () = tokio::time::sleep(IDLE_POLL_INTERVAL) => {}
            () = cancel_token.cancelled() => return None,
        }
    }
}

/// Runs the job's turn through a connected client, so the run is registered like any
/// prompt and its window shows the reply as it streams. Returns whether the turn failed.
async fn run_through_client(
    client: Arc<dyn SessionDriver>,
    session_id: &str,
    prompt: &str,
    cancel_token: &CancellationToken,
) -> bool {
    client.announce_session(session_id).await;
    match client
        .prompt(session_id, prompt, cancel_token.clone())
        .await
    {
        Ok(_) => false,
        Err(_) if cancel_token.is_cancelled() => false,
        Err(e) => {
            tracing::error!("Scheduled turn failed: {}", e);
            true
        }
    }
}

/// Runs the job's turn with no client watching. Returns whether the turn failed.
async fn run_directly(
    services: &Arc<StateMachineServices>,
    prompt: &str,
    session_config: SessionConfig,
    cancel_token: &CancellationToken,
) -> Result<bool> {
    use futures::StreamExt;

    let user_message = Message::user().with_text(prompt);
    let stream = services
        .reply(user_message, session_config, Some(cancel_token.clone()))
        .await?;
    let mut stream = std::pin::pin!(stream);
    while let Some(message_result) = stream.next().await {
        tokio::task::yield_now().await;
        if let Err(e) = message_result {
            tracing::error!("Error in services stream: {}", e);
            return Ok(true);
        }
    }
    Ok(false)
}

#[async_trait]
impl SchedulerTrait for Scheduler {
    /// A job that comes due before this waits for it.
    fn run_jobs_on(&self, services: &Arc<StateMachineServices>) {
        let _ = self.services.set(Arc::downgrade(services));
    }

    async fn add_scheduled_job(
        &self,
        job: ScheduledJob,
        make_copy: bool,
    ) -> Result<(), SchedulerError> {
        self.add_scheduled_job(job, make_copy).await
    }

    async fn add_scheduled_job_with_recipe(
        &self,
        job: ScheduledJob,
        validated_recipe: ValidatedScheduleRecipe,
    ) -> Result<(), SchedulerError> {
        self.add_scheduled_job_with_recipe(job, validated_recipe)
            .await
    }

    async fn schedule_recipe(
        &self,
        recipe_path: PathBuf,
        cron_schedule: Option<String>,
    ) -> Result<(), SchedulerError> {
        self.schedule_recipe(recipe_path, cron_schedule).await
    }

    async fn list_scheduled_jobs(&self) -> Vec<ScheduledJob> {
        self.list_scheduled_jobs().await
    }

    async fn remove_scheduled_job(
        &self,
        id: &str,
        remove_recipe: bool,
    ) -> Result<(), SchedulerError> {
        self.remove_scheduled_job(id, remove_recipe).await
    }

    async fn pause_schedule(&self, id: &str) -> Result<(), SchedulerError> {
        self.pause_schedule(id).await
    }

    async fn unpause_schedule(&self, id: &str) -> Result<(), SchedulerError> {
        self.unpause_schedule(id).await
    }

    async fn run_now(&self, id: &str) -> Result<String, SchedulerError> {
        self.run_now(id).await
    }

    async fn sessions(
        &self,
        sched_id: &str,
        limit: usize,
    ) -> Result<Vec<(String, Session)>, SchedulerError> {
        self.sessions(sched_id, limit).await
    }

    async fn update_schedule(
        &self,
        sched_id: &str,
        new_cron: String,
    ) -> Result<(), SchedulerError> {
        self.update_schedule(sched_id, new_cron).await
    }

    async fn kill_running_job(&self, sched_id: &str) -> Result<(), SchedulerError> {
        self.kill_running_job(sched_id).await
    }

    async fn get_running_job_info(
        &self,
        sched_id: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>, SchedulerError> {
        self.get_running_job_info(sched_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;
    use tokio::time::{sleep, Duration};

    fn create_test_recipe(dir: &Path, name: &str) -> PathBuf {
        let recipe_path = dir.join(format!("{}.yaml", name));
        fs::write(
            &recipe_path,
            format!(
                "version: 1.0.0\n\
                 title: {name}\n\
                 description: Scheduler test recipe\n\
                 prompt: test\n"
            ),
        )
        .unwrap();
        recipe_path
    }

    #[test]
    fn bounded_recipe_read_rejects_source_that_grew_after_validation() {
        let temp_dir = tempdir().unwrap();
        let source = temp_dir.path().join("source.yaml");
        fs::write(
            &source,
            "title: Valid\ndescription: Initially valid\nprompt: Run safely\n",
        )
        .unwrap();
        let validated = fs::read_to_string(&source).unwrap();
        serde_yaml::from_str::<Recipe>(&validated).unwrap();
        File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_len(MAX_SCHEDULE_RECIPE_BYTES + 1)
            .unwrap();

        let error = read_validated_schedule_recipe(&source).unwrap_err();

        assert!(error.to_string().contains("exceeds the 1048576 byte limit"));
    }

    #[tokio::test]
    async fn validated_recipe_bytes_and_base_are_persisted_after_source_replacement() {
        let temp_dir = tempdir().unwrap();
        let _guard =
            env_lock::lock_env([("GOOSE_PATH_ROOT", Some(temp_dir.path().to_str().unwrap()))]);
        let trusted_dir = temp_dir.path().join("trusted");
        let replacement_dir = temp_dir.path().join("replacement");
        fs::create_dir_all(&trusted_dir).unwrap();
        fs::create_dir_all(&replacement_dir).unwrap();
        let trusted_source = trusted_dir.join("source.yaml");
        let replacement_source = replacement_dir.join("source.yaml");
        let validated =
            b"title: Validated\ndescription: Original recipe\nprompt: Run safely\n".to_vec();
        let replacement =
            b"title: Replacement\ndescription: Swapped recipe\nprompt: Run something else\n";
        fs::write(&trusted_source, &validated).unwrap();
        serde_yaml::from_slice::<Recipe>(&validated).unwrap();
        fs::write(&replacement_source, replacement).unwrap();

        let storage_path = temp_dir.path().join("schedule.json");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();
        let job = ScheduledJob {
            id: "validated_recipe_copy".to_string(),
            source: replacement_source.to_string_lossy().into_owned(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler
            .add_scheduled_job_with_recipe(
                job,
                ValidatedScheduleRecipe::new(validated.clone(), trusted_source.clone()),
            )
            .await
            .unwrap();

        let jobs = scheduler.list_scheduled_jobs().await;
        let stored = jobs
            .iter()
            .find(|job| job.id == "validated_recipe_copy")
            .unwrap();
        assert_eq!(fs::read(&stored.source).unwrap(), validated);
        assert_eq!(stored.recipe_base_dir.as_deref(), trusted_dir.to_str());
        assert_ne!(
            stored.recipe_base_dir.as_deref(),
            replacement_source.parent().and_then(Path::to_str)
        );
    }

    #[test]
    fn validated_recipe_copy_rejects_oversized_bytes_without_destination() {
        let temp_dir = tempdir().unwrap();
        let destination = temp_dir.path().join("destination.yaml");
        let oversized = vec![0; (MAX_SCHEDULE_RECIPE_BYTES + 1) as usize];

        let error = write_schedule_recipe_bytes(&destination, &oversized).unwrap_err();

        assert!(error.to_string().contains("exceeds the 1048576 byte limit"));
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn schedule_add_rejects_invalid_recipe_before_copying_or_persisting() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("missing-title.yaml");
        fs::write(
            &recipe_path,
            "description: Missing title\nprompt: Run safely\n",
        )
        .unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();
        let job = ScheduledJob {
            id: "invalid_recipe".to_string(),
            source: recipe_path.to_string_lossy().into_owned(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        let error = scheduler.add_scheduled_job(job, true).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Recipe load error: Invalid recipe: missing field `title`"
        );
        assert!(scheduler.list_scheduled_jobs().await.is_empty());
        assert!(!temp_dir.path().join("scheduled_recipes").exists());
    }

    #[tokio::test]
    async fn schedule_add_preserves_validated_source_bytes() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("scalar-spelling.yaml");
        let source = b"title: 12345\ndescription: Preserve source bytes\nprompt: Run {{ count }}\nparameters:\n  - key: count\n    input_type: string\n    requirement: optional\n    default: 1e3\n    description: hi\n";
        fs::write(&recipe_path, source).unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();
        let job = ScheduledJob {
            id: "preserve_source".to_string(),
            source: recipe_path.to_string_lossy().into_owned(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler.add_scheduled_job(job, true).await.unwrap();

        let jobs = scheduler.list_scheduled_jobs().await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(fs::read(&jobs[0].source).unwrap(), source);
    }

    #[cfg(unix)]
    #[test]
    fn validated_recipe_copy_makes_existing_destination_owner_private() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempdir().unwrap();
        let destination = temp_dir.path().join("destination.yaml");
        fs::write(&destination, b"old contents").unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o644)).unwrap();

        write_schedule_recipe_bytes(&destination, b"private recipe").unwrap();

        assert_eq!(fs::read(&destination).unwrap(), b"private recipe");
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn test_list_orders_jobs_by_next_run() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();
        // Ids sort the opposite way from run times: December, July, then January.
        let in_sixty_days = Utc::now() + chrono::TimeDelta::days(60);
        for (id, cron, run_at) in [
            ("a_december", "0 0 0 1 12 *", None),
            ("b_july", "0 0 0 1 7 *", None),
            ("c_january", "0 0 0 1 1 *", None),
            ("d_one_time", "", Some(in_sixty_days)),
        ] {
            let recipe_path = create_test_recipe(temp_dir.path(), id);
            let job = ScheduledJob {
                id: id.to_string(),
                source: recipe_path.to_string_lossy().into_owned(),
                cron: cron.to_string(),
                run_at,
                working_dir: None,
                last_run: None,
                currently_running: false,
                paused: false,
                current_session_id: None,
                session_id: None,
                process_start_time: None,
                parameters: vec![],
                recipe_base_dir: None,
            };
            scheduler.add_scheduled_job(job, false).await.unwrap();
        }

        let mut cron_scheduler = scheduler.tokio_scheduler.clone();
        let mut next_runs = Vec::new();
        for job in scheduler.list_scheduled_jobs().await {
            let uuid = scheduler.jobs.lock().await[&job.id].0;
            let next = match job.run_at {
                Some(run_at) => Some(run_at),
                None => cron_scheduler.next_tick_for_job(uuid).await.unwrap(),
            };
            next_runs.push(next.expect("every job has a next run"));
        }

        assert_eq!(next_runs.len(), 4);
        assert!(next_runs.is_sorted());
    }

    #[tokio::test]
    async fn test_update_schedule_rejects_invalid_cron_without_changing_job() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "update_job");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();
        let original_cron = "0 0 0 1 1 *";
        let job = ScheduledJob {
            id: "update_job".to_string(),
            source: recipe_path.to_string_lossy().into_owned(),
            cron: original_cron.to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };
        scheduler.add_scheduled_job(job, false).await.unwrap();
        let original_uuid = scheduler.jobs.lock().await["update_job"].0;
        let mut cron_scheduler = scheduler.tokio_scheduler.clone();
        let original_tick = cron_scheduler
            .next_tick_for_job(original_uuid)
            .await
            .unwrap();
        assert!(original_tick.is_some());

        for invalid_cron in ["invalid", "0 0 25 * * *", "0 25 * * *"] {
            for _ in 0..2 {
                let error = scheduler
                    .update_schedule("update_job", invalid_cron.to_string())
                    .await
                    .unwrap_err();
                assert!(matches!(error, SchedulerError::CronParseError(_)));
                let jobs = scheduler.list_scheduled_jobs().await;
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].cron, original_cron);
                assert_eq!(scheduler.jobs.lock().await["update_job"].0, original_uuid);
                assert_eq!(
                    cron_scheduler
                        .next_tick_for_job(original_uuid)
                        .await
                        .unwrap(),
                    original_tick
                );
            }
        }
    }

    #[tokio::test]
    async fn test_job_runs_on_schedule() {
        let _guard = env_lock::lock_env([
            ("GOOSE_PROVIDER", Some("openai")),
            ("GOOSE_MODEL", Some("gpt-4o")),
            ("GOOSE_MODE", Some("approve")),
            ("OPENAI_API_KEY", Some("fake-openai-no-keyring")),
            ("OPENAI_CUSTOM_HEADERS", Some("")),
        ]);
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "scheduled_job");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager.clone())
            .await
            .unwrap();
        let _services =
            StateMachineServices::with_config(crate::agents::StateMachineServicesConfig::new(
                session_manager.clone(),
                crate::config::permission::PermissionManager::instance(),
                Some(scheduler.clone()),
                true,
                crate::agents::GoosePlatform::GooseCli,
            ));

        let job = ScheduledJob {
            id: "scheduled_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "* * * * * *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler.add_scheduled_job(job, true).await.unwrap();
        let (jobs, sessions) = tokio::time::timeout(Duration::from_secs(3), async {
            let mut poll = tokio::time::interval(Duration::from_secs(1));
            loop {
                poll.tick().await;
                let jobs = scheduler.list_scheduled_jobs().await;
                let sessions = session_manager
                    .list_sessions_by_types(&[SessionType::Scheduled])
                    .await
                    .unwrap();
                if jobs[0].last_run.is_some() && !sessions.is_empty() {
                    break (jobs, sessions);
                }
            }
        })
        .await
        .expect("Scheduled job should run and create a session within 3 seconds");

        assert!(jobs[0].last_run.is_some(), "Job should have run");
        assert!(
            !sessions.is_empty(),
            "Scheduled job should create a session"
        );
        assert_eq!(sessions[0].goose_mode, GooseMode::Auto);

        scheduler
            .remove_scheduled_job("scheduled_job", false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_now_runs_on_the_attached_services_and_releases_the_session() {
        let _guard = env_lock::lock_env([
            ("GOOSE_PROVIDER", Some("openai")),
            ("GOOSE_MODEL", Some("gpt-4o")),
            ("OPENAI_API_KEY", Some("fake-openai-no-keyring")),
            ("OPENAI_HOST", Some("http://127.0.0.1:9")),
            ("OPENAI_CUSTOM_HEADERS", Some("")),
        ]);
        let temp_dir = tempdir().unwrap();
        let recipe_path = create_test_recipe(temp_dir.path(), "run_now_job");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(
            temp_dir.path().join("schedule.json"),
            session_manager.clone(),
        )
        .await
        .unwrap();
        let job = ScheduledJob {
            id: "run_now_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };
        scheduler.add_scheduled_job(job, true).await.unwrap();

        let error = scheduler.run_now("run_now_job").await.unwrap_err();
        assert!(error.to_string().contains("No goose services"), "{error}");

        let services =
            StateMachineServices::with_config(crate::agents::StateMachineServicesConfig::new(
                session_manager.clone(),
                crate::config::permission::PermissionManager::instance(),
                Some(scheduler.clone()),
                true,
                crate::agents::GoosePlatform::GooseCli,
            ));
        let _ = scheduler.run_now("run_now_job").await;

        let sessions = session_manager
            .list_sessions_by_types(&[SessionType::Scheduled])
            .await
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(
            !services.tracks_confirmations_for(&sessions[0].id),
            "a finished job releases its session"
        );
    }

    #[tokio::test]
    async fn test_scheduled_run_uses_recipe_model_settings() {
        let _guard = env_lock::lock_env([
            ("GOOSE_PROVIDER", Some("openai")),
            ("GOOSE_MODEL", Some("gpt-4o")),
            ("OPENAI_API_KEY", Some("fake-openai-no-keyring")),
            ("OPENAI_HOST", Some("http://127.0.0.1:9")),
            ("OPENAI_CUSTOM_HEADERS", Some("")),
        ]);
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = temp_dir.path().join("recipe_settings.yaml");
        fs::write(
            &recipe_path,
            "title: recipe_settings\ndescription: Recipe with model settings\nprompt: test\nsettings:\n  goose_model: gpt-4o-mini\n  temperature: 0.3\n",
        )
        .unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager.clone())
            .await
            .unwrap();
        let _services =
            StateMachineServices::with_config(crate::agents::StateMachineServicesConfig::new(
                session_manager.clone(),
                crate::config::permission::PermissionManager::instance(),
                Some(scheduler.clone()),
                true,
                crate::agents::GoosePlatform::GooseCli,
            ));

        let job = ScheduledJob {
            id: "recipe_settings_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "* * * * * *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler.add_scheduled_job(job, true).await.unwrap();
        let model_config = tokio::time::timeout(Duration::from_secs(10), async {
            let mut poll = tokio::time::interval(Duration::from_millis(200));
            loop {
                poll.tick().await;
                let model_config = session_manager
                    .list_sessions_by_types(&[SessionType::Scheduled])
                    .await
                    .unwrap()
                    .into_iter()
                    .find_map(|session| session.model_config);
                if let Some(model_config) = model_config {
                    break model_config;
                }
            }
        })
        .await
        .expect("Scheduled job should create a session with a model config within 10 seconds");

        assert_eq!(model_config.model_name, "gpt-4o-mini");
        assert_eq!(model_config.temperature, Some(0.3));
        scheduler
            .remove_scheduled_job("recipe_settings_job", false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_paused_job_does_not_run() {
        let _guard = env_lock::lock_env([
            ("GOOSE_PROVIDER", Some("openai")),
            ("GOOSE_MODEL", Some("gpt-4o")),
            ("OPENAI_API_KEY", Some("fake-openai-no-keyring")),
            ("OPENAI_CUSTOM_HEADERS", Some("")),
        ]);
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "paused_job");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();

        let job = ScheduledJob {
            id: "paused_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "* * * * * *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler.add_scheduled_job(job, true).await.unwrap();
        scheduler.pause_schedule("paused_job").await.unwrap();
        sleep(Duration::from_millis(1500)).await;

        let jobs = scheduler.list_scheduled_jobs().await;
        assert!(jobs[0].last_run.is_none(), "Paused job should not run");
    }

    #[tokio::test]
    async fn test_remove_scheduled_job_respects_recipe_removal_flag() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "recipe_removal_flag_job");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();

        let job = ScheduledJob {
            id: "recipe_removal_flag_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler
            .add_scheduled_job(job.clone(), false)
            .await
            .unwrap();
        scheduler
            .remove_scheduled_job("recipe_removal_flag_job", false)
            .await
            .unwrap();
        assert!(
            recipe_path.exists(),
            "Recipe should be kept when remove_recipe is false"
        );

        scheduler.add_scheduled_job(job, false).await.unwrap();
        scheduler
            .remove_scheduled_job("recipe_removal_flag_job", true)
            .await
            .unwrap();
        assert!(
            !recipe_path.exists(),
            "Recipe should be deleted when remove_recipe is true"
        );
    }

    #[tokio::test]
    async fn removing_a_job_deletes_only_the_schedulers_own_recipe_copy() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "copied");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();

        let mut job = one_time_job(
            "copied",
            &recipe_path,
            Utc::now() + chrono::Duration::days(1),
        );
        scheduler
            .add_scheduled_job(job.clone(), true)
            .await
            .unwrap();
        let recipe_copy = PathBuf::from(&scheduler.list_scheduled_jobs().await[0].source);
        assert_eq!(
            recipe_copy.parent(),
            Some(temp_dir.path().join("scheduled_recipes").as_path())
        );

        scheduler
            .remove_scheduled_job("copied", false)
            .await
            .unwrap();
        assert!(
            !recipe_copy.exists(),
            "the scheduler's copy goes with the job"
        );
        assert!(recipe_path.exists(), "the user's recipe stays");

        job.id = "in-place".to_string();
        scheduler.add_scheduled_job(job, false).await.unwrap();
        scheduler
            .remove_scheduled_job("in-place", false)
            .await
            .unwrap();
        assert!(
            recipe_path.exists(),
            "a recipe the scheduler did not copy is never deleted"
        );
    }

    #[tokio::test]
    async fn test_kill_running_job_clears_state_and_persists() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "running_job");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path.clone(), session_manager)
            .await
            .unwrap();

        let job = ScheduledJob {
            id: "running_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        scheduler.add_scheduled_job(job, false).await.unwrap();
        {
            let mut jobs_guard = scheduler.jobs.lock().await;
            let (_, job) = jobs_guard.get_mut("running_job").unwrap();
            job.currently_running = true;
            job.current_session_id = Some("session-id".to_string());
            job.process_start_time = Some(Utc::now());
        }
        {
            let mut tasks = scheduler.running_tasks.lock().await;
            tasks.insert("running_job".to_string(), CancellationToken::new());
        }
        persist_jobs(&storage_path, &scheduler.jobs).await.unwrap();

        scheduler.kill_running_job("running_job").await.unwrap();

        let jobs = scheduler.list_scheduled_jobs().await;
        let killed_job = jobs.iter().find(|job| job.id == "running_job").unwrap();
        assert!(!killed_job.currently_running);
        assert!(killed_job.current_session_id.is_none());
        assert!(killed_job.process_start_time.is_none());
        assert!(scheduler.running_tasks.lock().await.is_empty());

        let persisted_jobs: Vec<ScheduledJob> =
            serde_json::from_str(&fs::read_to_string(storage_path).unwrap()).unwrap();
        let persisted_job = persisted_jobs
            .iter()
            .find(|job| job.id == "running_job")
            .unwrap();
        assert!(!persisted_job.currently_running);
        assert!(persisted_job.current_session_id.is_none());
        assert!(persisted_job.process_start_time.is_none());
    }

    #[tokio::test]
    async fn test_load_jobs_from_storage_clears_stale_running_state() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "stale_running_job");
        let started_at = Utc::now();
        let stale_job = ScheduledJob {
            id: "stale_running_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "0 0 0 1 1 *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: true,
            paused: false,
            current_session_id: Some("stale-session-id".to_string()),
            session_id: None,
            process_start_time: Some(started_at),
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };
        fs::write(
            &storage_path,
            serde_json::to_string_pretty(&vec![stale_job]).unwrap(),
        )
        .unwrap();

        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path.clone(), session_manager)
            .await
            .unwrap();

        let jobs = scheduler.list_scheduled_jobs().await;
        let loaded_job = jobs
            .iter()
            .find(|job| job.id == "stale_running_job")
            .unwrap();
        assert!(!loaded_job.currently_running);
        assert!(loaded_job.current_session_id.is_none());
        assert!(loaded_job.process_start_time.is_none());

        let persisted_jobs: Vec<ScheduledJob> =
            serde_json::from_str(&fs::read_to_string(storage_path).unwrap()).unwrap();
        let persisted_job = persisted_jobs
            .iter()
            .find(|job| job.id == "stale_running_job")
            .unwrap();
        assert!(!persisted_job.currently_running);
        assert!(persisted_job.current_session_id.is_none());
        assert!(persisted_job.process_start_time.is_none());
    }

    #[tokio::test]
    async fn test_job_with_no_prompt_is_rejected_at_add_time() {
        let temp_dir = tempdir().unwrap();
        let recipe_path = temp_dir.path().join("no_prompt.yaml");
        fs::write(
            &recipe_path,
            "title: missing\ndescription: no prompt or instructions\n",
        )
        .unwrap();

        let storage_path = temp_dir.path().join("schedule.json");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager).await.unwrap();

        let job = ScheduledJob {
            id: "no_prompt_job".to_string(),
            source: recipe_path.to_string_lossy().to_string(),
            cron: "* * * * * *".to_string(),
            run_at: None,
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        };

        let error = scheduler.add_scheduled_job(job, true).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            "Recipe load error: Invalid recipe: Recipe must specify at least one of `instructions` or `prompt`."
        );
        assert!(scheduler.list_scheduled_jobs().await.is_empty());
        assert!(!temp_dir.path().join("scheduled_recipes").exists());
    }

    fn one_time_job(id: &str, source: &Path, run_at: DateTime<Utc>) -> ScheduledJob {
        ScheduledJob {
            id: id.to_string(),
            source: source.to_string_lossy().into_owned(),
            cron: String::new(),
            run_at: Some(run_at),
            last_run: None,
            currently_running: false,
            paused: false,
            current_session_id: None,
            session_id: None,
            process_start_time: None,
            parameters: vec![],
            recipe_base_dir: None,
            working_dir: None,
        }
    }

    fn offline_provider_env(root: &Path) -> env_lock::EnvGuard<'static> {
        env_lock::lock_env([
            ("GOOSE_PATH_ROOT", Some(root.to_str().unwrap().to_string())),
            (
                "HOME",
                Some(root.join("home").to_str().unwrap().to_string()),
            ),
            ("GOOSE_PROVIDER", Some("openai".to_string())),
            ("GOOSE_MODEL", Some("gpt-4o".to_string())),
            ("OPENAI_API_KEY", Some("fake-openai-no-keyring".to_string())),
            ("OPENAI_HOST", Some("http://127.0.0.1:9".to_string())),
            ("OPENAI_CUSTOM_HEADERS", Some(String::new())),
        ])
    }

    fn attach_services(
        scheduler: &Arc<Scheduler>,
        session_manager: &Arc<SessionManager>,
    ) -> Arc<StateMachineServices> {
        StateMachineServices::with_config(crate::agents::StateMachineServicesConfig::new(
            session_manager.clone(),
            crate::config::permission::PermissionManager::instance(),
            Some(scheduler.clone()),
            true,
            crate::agents::GoosePlatform::GooseCli,
        ))
    }

    async fn scheduled_session_count(session_manager: &SessionManager) -> usize {
        session_manager
            .list_sessions_by_types(&[SessionType::Scheduled])
            .await
            .unwrap()
            .len()
    }

    async fn wait_until_retired(scheduler: &Scheduler, session_manager: &SessionManager) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut poll = tokio::time::interval(Duration::from_millis(200));
            loop {
                poll.tick().await;
                if scheduler.list_scheduled_jobs().await.is_empty()
                    && scheduled_session_count(session_manager).await > 0
                {
                    break;
                }
            }
        })
        .await
        .expect("one-time job should run and be removed within 10 seconds");
    }

    #[tokio::test]
    async fn one_time_job_runs_once_then_is_removed_with_its_recipe_copy() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let recipe_path = create_test_recipe(temp_dir.path(), "once");
        let storage_path = temp_dir.path().join("schedule.json");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path.clone(), session_manager.clone())
            .await
            .unwrap();
        let _services = attach_services(&scheduler, &session_manager);

        let mut job = one_time_job(
            "once",
            &recipe_path,
            Utc::now() + chrono::Duration::seconds(1),
        );
        job.cron = "0 0 0 1 1 *".to_string();
        scheduler.add_scheduled_job(job, true).await.unwrap();
        let stored = scheduler.list_scheduled_jobs().await;
        assert_eq!(stored[0].cron, "", "a one-time job carries no cron");
        let recipe_copy = PathBuf::from(&stored[0].source);
        assert!(recipe_copy.exists());

        wait_until_retired(&scheduler, &session_manager).await;
        sleep(Duration::from_millis(1500)).await;

        assert_eq!(scheduled_session_count(&session_manager).await, 1);
        assert!(
            !recipe_copy.exists(),
            "the scheduler's recipe copy is removed"
        );
        assert!(recipe_path.exists(), "the user's recipe is kept");
        let persisted: Vec<ScheduledJob> =
            serde_json::from_str(&fs::read_to_string(&storage_path).unwrap()).unwrap();
        assert!(persisted.is_empty());
    }

    #[tokio::test]
    async fn scheduled_run_starts_in_the_jobs_working_dir_or_else_home() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let home = temp_dir.path().join("home");
        let project = temp_dir.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(
            temp_dir.path().join("schedule.json"),
            session_manager.clone(),
        )
        .await
        .unwrap();
        let _services = attach_services(&scheduler, &session_manager);

        let run_at = Utc::now() + chrono::Duration::seconds(1);
        for (id, working_dir) in [
            ("in-project", Some(project.clone())),
            ("unset", None),
            ("gone", Some(temp_dir.path().join("gone"))),
        ] {
            let mut job = one_time_job(id, &create_test_recipe(temp_dir.path(), id), run_at);
            job.working_dir = working_dir;
            scheduler.add_scheduled_job(job, true).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while !scheduler.list_scheduled_jobs().await.is_empty() {
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("all three one-time jobs should run within 10 seconds");

        let mut started_in: Vec<(String, PathBuf)> = session_manager
            .list_sessions_by_types(&[SessionType::Scheduled])
            .await
            .unwrap()
            .into_iter()
            .map(|session| (session.schedule_id.unwrap(), session.working_dir))
            .collect();
        started_in.sort();
        assert_eq!(
            started_in,
            vec![
                ("gone".to_string(), home.clone()),
                ("in-project".to_string(), project),
                ("unset".to_string(), home),
            ]
        );
    }

    #[derive(Default)]
    struct RecordingClient {
        announced: std::sync::Mutex<Vec<String>>,
        prompted: std::sync::Mutex<Vec<(String, String)>>,
        busy: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl SessionDriver for RecordingClient {
        async fn announce_session(&self, session_id: &str) {
            self.announced.lock().unwrap().push(session_id.to_string());
        }

        async fn prompt(
            &self,
            session_id: &str,
            message: &str,
            _cancel: CancellationToken,
        ) -> std::result::Result<String, String> {
            self.prompted
                .lock()
                .unwrap()
                .push((session_id.to_string(), message.to_string()));
            Ok(String::new())
        }

        fn is_running(&self, _session_id: &str) -> bool {
            self.busy.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn is_loaded(&self, _session_id: &str) -> bool {
            false
        }

        async fn interrupt(&self, _session_id: &str) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn scheduled_turn_runs_through_the_latest_connected_client() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(
            temp_dir.path().join("schedule.json"),
            session_manager.clone(),
        )
        .await
        .unwrap();
        let services = attach_services(&scheduler, &session_manager);

        let client = Arc::new(RecordingClient::default());
        let attachment = |driver: Option<Arc<dyn SessionDriver>>| crate::agents::Attachment {
            client: crate::agents::extension_manager::client_context(
                &crate::agents::GoosePlatform::GooseDesktop,
                None,
            ),
            session_names: None,
            out_of_band_messages: None,
            session_driver: driver,
        };
        let gone = Arc::new(RecordingClient::default());
        services
            .attach_session("open-chat", 1, attachment(Some(client.clone())))
            .await;
        services
            .attach_session("other-chat", 2, attachment(Some(gone.clone())))
            .await;
        services.detach_connection(2).await;

        let run_at = Utc::now() + chrono::Duration::seconds(1);
        let job = one_time_job(
            "through-client",
            &create_test_recipe(temp_dir.path(), "through-client"),
            run_at,
        );
        scheduler.add_scheduled_job(job, true).await.unwrap();
        wait_until_retired(&scheduler, &session_manager).await;

        let session_id = session_manager
            .list_sessions_by_types(&[SessionType::Scheduled])
            .await
            .unwrap()
            .remove(0)
            .id;
        assert_eq!(*client.announced.lock().unwrap(), vec![session_id.clone()]);
        assert_eq!(
            *client.prompted.lock().unwrap(),
            vec![(session_id, "test".to_string())]
        );
        assert!(gone.prompted.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn job_for_an_existing_session_prompts_it_once_its_turn_ends() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(
            temp_dir.path().join("schedule.json"),
            session_manager.clone(),
        )
        .await
        .unwrap();
        let services = attach_services(&scheduler, &session_manager);
        let chat = session_manager
            .create_session(
                temp_dir.path().to_path_buf(),
                "chat".to_string(),
                SessionType::User,
                GooseMode::Auto,
            )
            .await
            .unwrap();

        let client = Arc::new(RecordingClient::default());
        client.busy.store(true, std::sync::atomic::Ordering::SeqCst);
        services
            .attach_session(
                &chat.id,
                1,
                crate::agents::Attachment {
                    client: crate::agents::extension_manager::client_context(
                        &crate::agents::GoosePlatform::GooseDesktop,
                        None,
                    ),
                    session_names: None,
                    out_of_band_messages: None,
                    session_driver: Some(client.clone()),
                },
            )
            .await;

        let mut job = one_time_job(
            "wake",
            &create_test_recipe(temp_dir.path(), "wake"),
            Utc::now(),
        );
        job.session_id = Some(chat.id.clone());
        scheduler.add_scheduled_job(job, true).await.unwrap();

        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(client.prompted.lock().unwrap().is_empty());
        assert_eq!(scheduler.list_scheduled_jobs().await.len(), 1);

        client
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !scheduler.list_scheduled_jobs().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("the job should prompt the session and be removed");

        assert_eq!(
            *client.prompted.lock().unwrap(),
            vec![(chat.id.clone(), "test".to_string())]
        );
        assert_eq!(scheduled_session_count(&session_manager).await, 0);
        assert_eq!(
            session_manager
                .get_session(&chat.id, false)
                .await
                .unwrap()
                .schedule_id,
            None
        );
    }

    #[tokio::test]
    async fn one_time_job_missed_while_goose_was_closed_runs_on_startup() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let recipe_path = create_test_recipe(temp_dir.path(), "missed");
        let storage_path = temp_dir.path().join("schedule.json");
        let job = one_time_job(
            "missed",
            &recipe_path,
            Utc::now() - chrono::Duration::hours(3),
        );
        fs::write(&storage_path, serde_json::to_string(&vec![job]).unwrap()).unwrap();

        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path, session_manager.clone())
            .await
            .unwrap();
        let _services = attach_services(&scheduler, &session_manager);

        wait_until_retired(&scheduler, &session_manager).await;
        assert_eq!(scheduled_session_count(&session_manager).await, 1);
        assert!(
            recipe_path.exists(),
            "a recipe outside scheduled_recipes/ is never deleted"
        );
    }

    #[tokio::test]
    async fn one_time_job_that_started_before_a_crash_never_runs_again() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let recipes_dir = temp_dir.path().join("scheduled_recipes");
        fs::create_dir_all(&recipes_dir).unwrap();
        let started = create_test_recipe(&recipes_dir, "started");
        let claimed = create_test_recipe(&recipes_dir, "claimed");
        let storage_path = temp_dir.path().join("schedule.json");
        let run_at = Utc::now() - chrono::Duration::minutes(10);

        let mut started_job = one_time_job("started", &started, run_at);
        started_job.last_run = Some(run_at);
        started_job.currently_running = true;
        let claimed_job = one_time_job("claimed", &claimed, run_at);
        assert!(claim_one_time_run(&storage_path, &claimed_job));
        fs::write(
            &storage_path,
            serde_json::to_string(&vec![started_job, claimed_job]).unwrap(),
        )
        .unwrap();

        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path.clone(), session_manager.clone())
            .await
            .unwrap();
        let _services = attach_services(&scheduler, &session_manager);
        sleep(Duration::from_millis(1500)).await;

        assert!(scheduler.list_scheduled_jobs().await.is_empty());
        assert_eq!(scheduled_session_count(&session_manager).await, 0);
        assert!(!started.exists());
        assert!(!claimed.exists());
        let persisted: Vec<ScheduledJob> =
            serde_json::from_str(&fs::read_to_string(&storage_path).unwrap()).unwrap();
        assert!(persisted.is_empty());
    }

    #[test]
    fn only_the_first_claim_on_a_one_time_run_wins() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let run_at = Utc::now();
        let job = one_time_job("a/b c", Path::new("unused.yaml"), run_at);

        assert!(claim_one_time_run(&storage_path, &job));
        assert!(!claim_one_time_run(&storage_path, &job));
        assert!(one_time_job_is_spent(&storage_path, &job));

        let rescheduled = one_time_job(
            "a/b c",
            Path::new("unused.yaml"),
            run_at + chrono::Duration::hours(1),
        );
        assert!(claim_one_time_run(&storage_path, &rescheduled));
    }

    #[tokio::test]
    async fn one_time_job_due_while_paused_runs_when_unpaused() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let recipe_path = create_test_recipe(temp_dir.path(), "paused_once");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(
            temp_dir.path().join("schedule.json"),
            session_manager.clone(),
        )
        .await
        .unwrap();
        let _services = attach_services(&scheduler, &session_manager);

        let job = one_time_job(
            "paused_once",
            &recipe_path,
            Utc::now() + chrono::Duration::seconds(1),
        );
        scheduler.add_scheduled_job(job, true).await.unwrap();
        scheduler.pause_schedule("paused_once").await.unwrap();
        sleep(Duration::from_millis(2500)).await;
        assert_eq!(scheduled_session_count(&session_manager).await, 0);
        assert_eq!(scheduler.list_scheduled_jobs().await.len(), 1);

        scheduler.unpause_schedule("paused_once").await.unwrap();
        wait_until_retired(&scheduler, &session_manager).await;
        assert_eq!(scheduled_session_count(&session_manager).await, 1);
    }

    #[tokio::test]
    async fn run_now_consumes_a_one_time_job() {
        let temp_dir = tempdir().unwrap();
        let _guard = offline_provider_env(temp_dir.path());
        let recipe_path = create_test_recipe(temp_dir.path(), "early");
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(
            temp_dir.path().join("schedule.json"),
            session_manager.clone(),
        )
        .await
        .unwrap();
        let _services = attach_services(&scheduler, &session_manager);

        let job = one_time_job(
            "early",
            &recipe_path,
            Utc::now() + chrono::Duration::seconds(2),
        );
        scheduler.add_scheduled_job(job, true).await.unwrap();
        let _ = scheduler.run_now("early").await;
        assert!(scheduler.list_scheduled_jobs().await.is_empty());

        sleep(Duration::from_millis(3500)).await;
        assert_eq!(
            scheduled_session_count(&session_manager).await,
            1,
            "the timer must not run the job a second time"
        );
    }

    #[tokio::test]
    async fn schedule_json_written_before_one_time_jobs_still_loads() {
        let temp_dir = tempdir().unwrap();
        let storage_path = temp_dir.path().join("schedule.json");
        let recipe_path = create_test_recipe(temp_dir.path(), "legacy");
        fs::write(
            &storage_path,
            serde_json::json!([{
                "id": "legacy",
                "source": recipe_path.to_string_lossy(),
                "cron": "0 0 9 * * *",
                "last_run": null,
                "currently_running": false,
                "paused": false,
                "current_session_id": null,
                "process_start_time": null,
            }])
            .to_string(),
        )
        .unwrap();

        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let scheduler = Scheduler::new(storage_path.clone(), session_manager)
            .await
            .unwrap();

        let jobs = scheduler.list_scheduled_jobs().await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cron, "0 0 9 * * *");
        assert!(!jobs[0].is_one_time());
        persist_jobs(&storage_path, &scheduler.jobs).await.unwrap();
        assert!(!fs::read_to_string(&storage_path)
            .unwrap()
            .contains("run_at"));
    }
}
