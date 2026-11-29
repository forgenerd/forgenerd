//! `/api/v1/registries`: logins for private container registries.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use axum::{Json, Router};
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};

use super::AppState;
use crate::auth::AuthUser;
use crate::auth::crypto::aad;
use crate::db::new_id;
use crate::error::{AppError, AppResult};
use crate::registry;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list).post(create))
        .route("/{id}", delete(remove))
}

/// The password is write-only.
#[derive(Serialize, sqlx::FromRow)]
struct Registry {
    id: String,
    host: String,
    username: String,
    created_at: NaiveDateTime,
}

async fn list(_: AuthUser, State(state): State<AppState>) -> AppResult<Json<Vec<Registry>>> {
    Ok(Json(
        sqlx::query_as::<_, Registry>(
            "SELECT id, host, username, created_at FROM registries ORDER BY host",
        )
        .fetch_all(&state.db)
        .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRegistry {
    host: String,
    username: String,
    /// Password or access token.
    password: String,
}

async fn create(
    _: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateRegistry>,
) -> AppResult<(StatusCode, Json<Registry>)> {
    let host = registry::normalize_host(&req.host)?;
    let username = req.username.trim();
    if username.is_empty() || username.len() > 256 || username.chars().any(char::is_control) {
        return Err(AppError::validation("username must be 1-256 characters"));
    }
    let password = req.password.trim();
    if password.is_empty() || password.len() > 4096 || password.chars().any(char::is_control) {
        return Err(AppError::validation("password must be 1-4096 characters"));
    }
    let id = new_id();
    let password_enc = state
        .cipher
        .encrypt(password, &aad("registries", &id, "password_enc"))?;
    let inserted = sqlx::query(
        "INSERT INTO registries (id, host, username, password_enc) VALUES (?, ?, ?, ?) \
         ON CONFLICT(host) DO NOTHING",
    )
    .bind(&id)
    .bind(&host)
    .bind(username)
    .bind(password_enc)
    .execute(&state.db)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(AppError::Conflict(format!(
            "{host} already has a login; remove it first to replace it"
        )));
    }
    let registry = sqlx::query_as::<_, Registry>(
        "SELECT id, host, username, created_at FROM registries WHERE id = ?",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(registry)))
}

async fn remove(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    let result = sqlx::query("DELETE FROM registries WHERE id = ?")
        .bind(&id)
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}
