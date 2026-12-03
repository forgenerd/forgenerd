//! `/api/v1/jobs` and `/api/v1/commands`: scheduled and one-off commands run in an
//! app's image.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

use super::AppState;
use crate::auth::AuthUser;
use crate::backup::parse_cron;
use crate::db::new_id;
use crate::error::{AppError, AppResult};
use crate::jobs::{self, Job};
use crate::validate;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_jobs).post(create_job))
        .route("/{id}", get(show_job).patch(update_job).delete(delete_job))
        .route("/{id}/run", post(run_job))
        .route("/{id}/runs", get(list_runs))
}

#[derive(Serialize)]
struct JobView {
    id: String,
    app_id: String,
    command: String,
    cron_expr: String,
    enabled: bool,
    /// Next scheduled run (UTC), when enabled.
    next_run_at: Option<chrono::DateTime<chrono::Utc>>,
    last_run: Option<Run>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Run {
    id: String,
    status: String,
    trigger: String,
    output: Option<String>,
    error: Option<String>,
    started_at: NaiveDateTime,
    finished_at: Option<NaiveDateTime>,
}

async fn view(state: &AppState, job: Job) -> AppResult<JobView> {
    let last_run = sqlx::query_as::<_, Run>(
        "SELECT id, status, trigger, output, error, started_at, finished_at FROM job_runs \
         WHERE job_id = ? ORDER BY started_at DESC, id DESC LIMIT 1",
    )
    .bind(&job.id)
    .fetch_optional(&state.db)
    .await?;
    let next_run_at = job
        .enabled
        .then(|| parse_cron(&job.cron_expr).ok())
        .flatten()
        .and_then(|cron| cron.find_next_occurrence(&chrono::Utc::now(), false).ok());
    Ok(JobView {
        id: job.id,
        app_id: job.app_id,
        command: job.command,
        cron_expr: job.cron_expr,
        enabled: job.enabled,
        next_run_at,
        last_run,
    })
}

#[derive(Deserialize)]
struct ListQuery {
    app_id: Option<String>,
}

async fn list_jobs(
    _: AuthUser,
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Vec<JobView>>> {
    let jobs = sqlx::query_as::<_, Job>(
        "SELECT id, app_id, command, cron_expr, enabled FROM jobs \
         WHERE ?1 IS NULL OR app_id = ?1 ORDER BY created_at, id",
    )
    .bind(&query.app_id)
    .fetch_all(&state.db)
    .await?;
    let mut out = Vec::with_capacity(jobs.len());
    for job in jobs {
        out.push(view(&state, job).await?);
    }
    Ok(Json(out))
}

async fn show_job(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<JobView>> {
    let job = jobs::fetch(&state.db, &id).await?;
    Ok(Json(view(&state, job).await?))
}

fn validate_command(command: &str) -> AppResult<()> {
    if command.trim().is_empty() {
        return Err(AppError::validation("command is required"));
    }
    validate::shell_command("command", command)
}

#[derive(Deserialize)]
struct CreateJob {
    app_id: String,
    command: String,
    cron_expr: String,
}

async fn create_job(
    _: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateJob>,
) -> AppResult<(StatusCode, Json<JobView>)> {
    validate_command(&req.command)?;
    parse_cron(&req.cron_expr)?;
    let deploy_type: String = sqlx::query_scalar("SELECT deploy_type FROM apps WHERE id = ?")
        .bind(&req.app_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::validation("app_id does not exist"))?;
    if deploy_type == "compose" {
        return Err(AppError::validation(
            "scheduled jobs apply to image and git apps",
        ));
    }
    let id = new_id();
    sqlx::query("INSERT INTO jobs (id, app_id, command, cron_expr) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(&req.app_id)
        .bind(req.command.trim())
        .bind(req.cron_expr.trim())
        .execute(&state.db)
        .await?;
    let job = jobs::fetch(&state.db, &id).await?;
    Ok((StatusCode::CREATED, Json(view(&state, job).await?)))
}

#[derive(Deserialize)]
struct UpdateJob {
    command: Option<String>,
    cron_expr: Option<String>,
    enabled: Option<bool>,
}

async fn update_job(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateJob>,
) -> AppResult<Json<JobView>> {
    jobs::fetch(&state.db, &id).await?;
    if let Some(command) = &req.command {
        validate_command(command)?;
    }
    if let Some(expr) = &req.cron_expr {
        parse_cron(expr)?;
    }
    sqlx::query(
        "UPDATE jobs SET command = COALESCE(?, command), cron_expr = COALESCE(?, cron_expr), \
         enabled = COALESCE(?, enabled) WHERE id = ?",
    )
    .bind(req.command.as_deref().map(str::trim))
    .bind(req.cron_expr.as_deref().map(str::trim))
    .bind(req.enabled)
    .bind(&id)
    .execute(&state.db)
    .await?;
    let job = jobs::fetch(&state.db, &id).await?;
    Ok(Json(view(&state, job).await?))
}

async fn delete_job(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    let result = sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(&id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct RunStarted {
    run_id: String,
}

async fn run_job(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<(StatusCode, Json<RunStarted>)> {
    let run_id = jobs::start_detached(&state, &id).await?;
    Ok((StatusCode::ACCEPTED, Json(RunStarted { run_id })))
}

async fn list_runs(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<Run>>> {
    jobs::fetch(&state.db, &id).await?;
    Ok(Json(
        sqlx::query_as::<_, Run>(
            "SELECT id, status, trigger, output, error, started_at, finished_at FROM job_runs \
             WHERE job_id = ? ORDER BY started_at DESC, id DESC",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await?,
    ))
}

/// `/api/v1/commands`: one-off commands run on demand in an app's image.
pub fn command_routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_commands).post(run_command))
        .route("/{id}", get(show_command))
}

#[derive(Serialize, sqlx::FromRow)]
struct CommandRun {
    id: String,
    app_id: String,
    command: String,
    status: String,
    output: Option<String>,
    error: Option<String>,
    started_at: NaiveDateTime,
    finished_at: Option<NaiveDateTime>,
}

async fn fetch_command(state: &AppState, id: &str) -> AppResult<CommandRun> {
    sqlx::query_as::<_, CommandRun>(
        "SELECT id, app_id, command, status, output, error, started_at, finished_at \
         FROM command_runs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)
}

#[derive(Deserialize)]
struct RunCommand {
    app_id: String,
    command: String,
}

async fn run_command(
    _: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<RunCommand>,
) -> AppResult<(StatusCode, Json<CommandRun>)> {
    validate_command(&req.command)?;
    let id = jobs::start_command(&state, &req.app_id, req.command.trim()).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(fetch_command(&state, &id).await?),
    ))
}

async fn list_commands(
    _: AuthUser,
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Vec<CommandRun>>> {
    Ok(Json(
        sqlx::query_as::<_, CommandRun>(
            "SELECT id, app_id, command, status, output, error, started_at, finished_at \
             FROM command_runs WHERE ?1 IS NULL OR app_id = ?1 \
             ORDER BY started_at DESC, id DESC",
        )
        .bind(&query.app_id)
        .fetch_all(&state.db)
        .await?,
    ))
}

async fn show_command(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<CommandRun>> {
    Ok(Json(fetch_command(&state, &id).await?))
}
