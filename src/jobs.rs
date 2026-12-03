//! Commands run in a one-off container from an app's active image, with the app's env,
//! volumes and limits (like a release command): scheduled jobs on a cron schedule, and
//! one-off commands started on demand.

use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};
use sqlx::SqlitePool;
use tokio::sync::mpsc;

use crate::api::AppState;
use crate::backup::parse_cron;
use crate::db::models::App;
use crate::db::new_id;
use crate::deploy::pipeline;
use crate::error::{AppError, AppResult};
use crate::notify::{self, Event};

/// A run that takes longer is stopped and recorded as failed.
pub const TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Runs kept per job; older ones are deleted when a run finishes.
const KEEP_RUNS: i64 = 50;
/// Output kept per run: the last lines, each capped.
const OUTPUT_LINES: usize = 100;
const OUTPUT_LINE_CHARS: usize = 500;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Job {
    pub id: String,
    pub app_id: String,
    pub command: String,
    pub cron_expr: String,
    pub enabled: bool,
}

pub async fn fetch(db: &SqlitePool, id: &str) -> AppResult<Job> {
    sqlx::query_as::<_, Job>(
        "SELECT id, app_id, command, cron_expr, enabled FROM jobs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or(AppError::NotFound)
}

/// Enabled jobs whose schedule matches `minute` (seconds ignored). Jobs of stopped or
/// never-deployed apps are skipped.
pub async fn due_jobs(state: &AppState, minute: DateTime<Utc>) -> AppResult<Vec<String>> {
    let minute = minute
        .with_second(0)
        .and_then(|m| m.with_nanosecond(0))
        .unwrap_or(minute);
    let jobs: Vec<(String, String)> = sqlx::query_as(
        "SELECT jobs.id, jobs.cron_expr FROM jobs JOIN apps ON apps.id = jobs.app_id \
         WHERE jobs.enabled = 1 AND apps.status != 'stopped' \
         AND apps.active_deployment_id IS NOT NULL",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(jobs
        .into_iter()
        .filter(|(id, expr)| match parse_cron(expr) {
            Ok(cron) => cron.is_time_matching(&minute).unwrap_or(false),
            Err(_) => {
                tracing::warn!(job = %id, "skipping job with invalid cron");
                false
            }
        })
        .map(|(id, _)| id)
        .collect())
}

/// Tick at the start of every minute and start due jobs in the background.
pub fn spawn_scheduler(state: AppState) {
    tokio::spawn(async move {
        loop {
            let wait = 60 - u64::from(Utc::now().second());
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let ids = match due_jobs(&state, Utc::now()).await {
                Ok(ids) => ids,
                Err(err) => {
                    tracing::warn!(error = %err, "loading jobs failed");
                    continue;
                }
            };
            for id in ids {
                let state = state.clone();
                tokio::spawn(async move {
                    match start(&state, &id, "schedule").await {
                        Ok(Some((_, run))) => run.await,
                        Ok(None) => {
                            tracing::warn!(job = %id, "previous run still in progress; skipped")
                        }
                        Err(err) => tracing::warn!(job = %id, error = %err, "job could not start"),
                    }
                });
            }
        }
    });
}

/// Record a run and return its id and future, or `None` if the job is already running.
pub async fn start(
    state: &AppState,
    job_id: &str,
    trigger: &'static str,
) -> AppResult<Option<(String, impl Future<Output = ()> + use<>)>> {
    let lock = state.deploy_locks.get(&format!("job:{job_id}"));
    let Ok(guard) = lock.try_lock_owned() else {
        return Ok(None);
    };
    let job = fetch(&state.db, job_id).await?;
    let run_id = new_id();
    sqlx::query("INSERT INTO job_runs (id, job_id, status, trigger) VALUES (?, ?, 'running', ?)")
        .bind(&run_id)
        .bind(&job.id)
        .bind(trigger)
        .execute(&state.db)
        .await?;
    let state = state.clone();
    let id = run_id.clone();
    Ok(Some((id, async move {
        let _guard = guard;
        run(&state, &job, &run_id).await;
    })))
}

/// Spawn a run in the background; returns its id (for the manual-run endpoint).
pub async fn start_detached(state: &AppState, job_id: &str) -> AppResult<String> {
    let (run_id, run) = start(state, job_id, "manual")
        .await?
        .ok_or_else(|| AppError::Conflict("this job is already running".into()))?;
    tokio::spawn(run);
    Ok(run_id)
}

async fn run(state: &AppState, job: &Job, run_id: &str) {
    let (result, output) = run_in_image(state, &job.app_id, run_id, &job.command).await;
    let (status, error) = outcome(&result);
    let recorded = sqlx::query(
        "UPDATE job_runs SET status = ?, output = ?, error = ?, finished_at = CURRENT_TIMESTAMP \
         WHERE id = ?",
    )
    .bind(status)
    .bind(&output)
    .bind(&error)
    .bind(run_id)
    .execute(&state.db)
    .await;
    if let Err(err) = recorded {
        tracing::error!(error = %err, "recording job run");
    }
    let pruned = sqlx::query(
        "DELETE FROM job_runs WHERE job_id = ? AND id NOT IN \
         (SELECT id FROM job_runs WHERE job_id = ? ORDER BY started_at DESC, id DESC LIMIT ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(KEEP_RUNS)
    .execute(&state.db)
    .await;
    if let Err(err) = pruned {
        tracing::warn!(error = %err, "pruning job runs");
    }

    let Some(error) = error else {
        tracing::info!(job = %job.id, "job succeeded");
        return;
    };
    tracing::warn!(job = %job.id, %error, "job failed");
    let app_name: Option<String> = sqlx::query_scalar("SELECT name FROM apps WHERE id = ?")
        .bind(&job.app_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
    notify::dispatch(
        state.db.clone(),
        state.cipher.clone(),
        Event {
            kind: notify::JOB_FAILED,
            app_id: job.app_id.clone(),
            app_name: app_name.unwrap_or_else(|| job.app_id.clone()),
            from: job.command.clone(),
            to: "failed".into(),
            detail: error,
        },
    );
}

fn outcome(result: &AppResult<()>) -> (&'static str, Option<String>) {
    match result {
        Ok(()) => ("succeeded", None),
        Err(err) => ("failed", Some(err.to_string())),
    }
}

/// Run `command` in a one-off container from the app's active image; returns the result
/// and the last lines of its output.
async fn run_in_image(
    state: &AppState,
    app_id: &str,
    run_id: &str,
    command: &str,
) -> (AppResult<()>, Option<String>) {
    let (tx, mut rx) = mpsc::channel::<String>(256);
    let collector = tokio::spawn(async move {
        let mut tail = VecDeque::with_capacity(OUTPUT_LINES);
        while let Some(line) = rx.recv().await {
            if tail.len() == OUTPUT_LINES {
                tail.pop_front();
            }
            tail.push_back(line.chars().take(OUTPUT_LINE_CHARS).collect::<String>());
        }
        Vec::from(tail).join("\n")
    });
    let result = execute(state, app_id, run_id, command, tx).await;
    let output = collector.await.unwrap_or_default();
    (result, (!output.is_empty()).then_some(output))
}

async fn execute(
    state: &AppState,
    app_id: &str,
    run_id: &str,
    command: &str,
    log_tx: mpsc::Sender<String>,
) -> AppResult<()> {
    let app = sqlx::query_as::<_, App>(concat!(
        "SELECT ",
        crate::app_columns!(),
        " FROM apps WHERE id = ?"
    ))
    .bind(app_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let image: Option<String> =
        sqlx::query_scalar("SELECT image_ref FROM deployments WHERE id = ?")
            .bind(&app.active_deployment_id)
            .fetch_optional(&state.db)
            .await?
            .flatten();
    let image =
        image.ok_or_else(|| AppError::Conflict("the app has not been deployed yet".into()))?;
    // Labelled with the run id, not the active deployment: no deployment owns this
    // container, so startup cleanup removes one left behind by a crash.
    let spec = pipeline::container_spec(state, &app, run_id, image).await?;
    state
        .registry
        .get(&app.node_id)?
        .run_command(&spec, command, TIMEOUT, log_tx)
        .await
}

/// Start a one-off command in the app's active image in the background; returns the run
/// id. Only image and git apps that have been deployed can run commands.
pub async fn start_command(state: &AppState, app_id: &str, command: &str) -> AppResult<String> {
    let app: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT deploy_type, active_deployment_id FROM apps WHERE id = ?")
            .bind(app_id)
            .fetch_optional(&state.db)
            .await?;
    let (deploy_type, active) = app.ok_or_else(|| AppError::validation("app_id does not exist"))?;
    if deploy_type == "compose" {
        return Err(AppError::validation("commands apply to image and git apps"));
    }
    if active.is_none() {
        return Err(AppError::Conflict(
            "the app has not been deployed yet".into(),
        ));
    }
    let run_id = new_id();
    sqlx::query(
        "INSERT INTO command_runs (id, app_id, command, status) VALUES (?, ?, ?, 'running')",
    )
    .bind(&run_id)
    .bind(app_id)
    .bind(command)
    .execute(&state.db)
    .await?;
    let state = state.clone();
    let (app_id, command, id) = (app_id.to_string(), command.to_string(), run_id.clone());
    tokio::spawn(async move {
        let (result, output) = run_in_image(&state, &app_id, &id, &command).await;
        let (status, error) = outcome(&result);
        match &error {
            Some(error) => tracing::warn!(app = %app_id, %error, "command failed"),
            None => tracing::info!(app = %app_id, "command succeeded"),
        }
        let recorded = sqlx::query(
            "UPDATE command_runs SET status = ?, output = ?, error = ?, \
             finished_at = CURRENT_TIMESTAMP WHERE id = ?",
        )
        .bind(status)
        .bind(&output)
        .bind(&error)
        .bind(&id)
        .execute(&state.db)
        .await;
        if let Err(err) = recorded {
            tracing::error!(error = %err, "recording command run");
        }
        let pruned = sqlx::query(
            "DELETE FROM command_runs WHERE app_id = ? AND status != 'running' AND id NOT IN \
             (SELECT id FROM command_runs WHERE app_id = ? \
              ORDER BY started_at DESC, id DESC LIMIT ?)",
        )
        .bind(&app_id)
        .bind(&app_id)
        .bind(KEEP_RUNS)
        .execute(&state.db)
        .await;
        if let Err(err) = pruned {
            tracing::warn!(error = %err, "pruning command runs");
        }
    });
    Ok(run_id)
}

/// Job and command runs interrupted by a restart can never finish; mark them failed.
pub async fn fail_interrupted(db: &SqlitePool) -> sqlx::Result<u64> {
    let mut count = 0;
    for query in [
        "UPDATE job_runs SET status = 'failed', error = 'interrupted by a restart', \
         finished_at = CURRENT_TIMESTAMP WHERE status = 'running'",
        "UPDATE command_runs SET status = 'failed', error = 'interrupted by a restart', \
         finished_at = CURRENT_TIMESTAMP WHERE status = 'running'",
    ] {
        count += sqlx::query(query).execute(db).await?.rows_affected();
    }
    Ok(count)
}
