//! Environment variables, stored encrypted: an app's own (`env_vars`) and the template
//! each new preview of it starts with (`preview_env_vars`). Both follow the same rules:
//! secret values are write-only, and `build` can change without resending a value.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::AppState;
use crate::auth::crypto::aad;
use crate::db::models::EnvVarRow;
use crate::db::new_id;
use crate::error::{AppError, AppResult};
use crate::validate;

/// Which set of variables. Each maps to static SQL, never a string-built query.
#[derive(Clone, Copy)]
pub(crate) enum EnvTable {
    App,
    PreviewTemplate,
}

impl EnvTable {
    /// Table name in the ciphertext's AAD.
    fn aad_table(self) -> &'static str {
        match self {
            Self::App => "env_vars",
            Self::PreviewTemplate => "preview_env_vars",
        }
    }
    fn select_rows(self) -> &'static str {
        match self {
            Self::App => {
                "SELECT id, key, value_enc, is_secret, build FROM env_vars \
                 WHERE app_id = ? ORDER BY key"
            }
            Self::PreviewTemplate => {
                "SELECT id, key, value_enc, is_secret, build FROM preview_env_vars \
                 WHERE app_id = ? ORDER BY key"
            }
        }
    }
    fn select_id(self) -> &'static str {
        match self {
            Self::App => "SELECT id FROM env_vars WHERE app_id = ? AND key = ?",
            Self::PreviewTemplate => "SELECT id FROM preview_env_vars WHERE app_id = ? AND key = ?",
        }
    }
    fn delete(self) -> &'static str {
        match self {
            Self::App => "DELETE FROM env_vars WHERE id = ?",
            Self::PreviewTemplate => "DELETE FROM preview_env_vars WHERE id = ?",
        }
    }
    fn set_build(self) -> &'static str {
        match self {
            Self::App => "UPDATE env_vars SET build = ? WHERE id = ?",
            Self::PreviewTemplate => "UPDATE preview_env_vars SET build = ? WHERE id = ?",
        }
    }
    fn upsert(self) -> &'static str {
        match self {
            Self::App => {
                "INSERT INTO env_vars (id, app_id, key, value_enc, is_secret, build) \
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET \
                 value_enc = excluded.value_enc, is_secret = excluded.is_secret, \
                 build = excluded.build"
            }
            Self::PreviewTemplate => {
                "INSERT INTO preview_env_vars (id, app_id, key, value_enc, is_secret, build) \
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET \
                 value_enc = excluded.value_enc, is_secret = excluded.is_secret, \
                 build = excluded.build"
            }
        }
    }
}

/// A new value replaces the variable (`is_secret` defaults to true, `build` to false).
/// Without a value, only `build` changes on an existing variable, so a stored secret
/// can be passed to builds without typing it again.
#[derive(Deserialize)]
pub(super) struct EnvInput {
    pub value: Option<String>,
    pub is_secret: Option<bool>,
    pub build: Option<bool>,
}

/// Changes by key; `null` deletes the variable.
pub(super) type EnvPatch = BTreeMap<String, Option<EnvInput>>;

#[derive(Serialize)]
pub(super) struct EnvVarView {
    key: String,
    /// `null` for secrets: values are never returned once stored.
    value: Option<String>,
    is_secret: bool,
    /// Also passed to git app builds.
    build: bool,
}

/// A decrypted variable.
pub(crate) struct EnvValue {
    pub key: String,
    pub value: String,
    pub is_secret: bool,
    pub build: bool,
}

pub(super) fn validate_patch(patch: &EnvPatch) -> AppResult<()> {
    for (key, input) in patch {
        validate::env_key(key)?;
        let Some(input) = input else { continue };
        match &input.value {
            Some(value) => validate::env_value(key, value)?,
            None if input.is_secret.is_some() => {
                return Err(AppError::validation(format!(
                    "{key}: is_secret can only change together with a new value"
                )));
            }
            None if input.build.is_none() => {
                return Err(AppError::validation(format!(
                    "{key}: value or build is required"
                )));
            }
            None => {}
        }
        if input.build == Some(true) {
            validate::build_env_key(key)?;
        }
    }
    Ok(())
}

/// Apply a validated patch inside the caller's transaction.
pub(super) async fn apply_patch(
    tx: &mut sqlx::SqliteConnection,
    state: &AppState,
    table: EnvTable,
    app_id: &str,
    patch: &EnvPatch,
) -> AppResult<()> {
    for (key, input) in patch {
        let existing: Option<String> = sqlx::query_scalar(table.select_id())
            .bind(app_id)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
        match (input, existing) {
            (None, Some(row_id)) => {
                sqlx::query(table.delete())
                    .bind(row_id)
                    .execute(&mut *tx)
                    .await?;
            }
            (None, None) => {}
            (
                Some(EnvInput {
                    value: None, build, ..
                }),
                existing,
            ) => {
                let row_id = existing.ok_or_else(|| {
                    AppError::validation(format!("{key}: value is required for a new variable"))
                })?;
                sqlx::query(table.set_build())
                    .bind(build.unwrap_or(false))
                    .bind(row_id)
                    .execute(&mut *tx)
                    .await?;
            }
            (
                Some(EnvInput {
                    value: Some(value),
                    is_secret,
                    build,
                }),
                existing,
            ) => {
                let var = EnvValue {
                    key: key.clone(),
                    value: value.clone(),
                    is_secret: is_secret.unwrap_or(true),
                    build: build.unwrap_or(false),
                };
                write(tx, state, table, app_id, existing, &var).await?;
            }
        }
    }
    Ok(())
}

/// Insert or update one encrypted variable. `existing` is the row id if the key exists:
/// the AAD binds the ciphertext to the row id, so an existing id must be reused.
pub(crate) async fn write(
    tx: &mut sqlx::SqliteConnection,
    state: &AppState,
    table: EnvTable,
    app_id: &str,
    existing: Option<String>,
    var: &EnvValue,
) -> AppResult<()> {
    let row_id = existing.unwrap_or_else(new_id);
    let enc = state
        .cipher
        .encrypt(&var.value, &aad(table.aad_table(), &row_id, "value_enc"))?;
    sqlx::query(table.upsert())
        .bind(&row_id)
        .bind(app_id)
        .bind(&var.key)
        .bind(enc)
        .bind(var.is_secret)
        .bind(var.build)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

async fn rows(state: &AppState, table: EnvTable, app_id: &str) -> AppResult<Vec<EnvVarRow>> {
    Ok(sqlx::query_as::<_, EnvVarRow>(table.select_rows())
        .bind(app_id)
        .fetch_all(&state.db)
        .await?)
}

fn decrypt(state: &AppState, table: EnvTable, row: &EnvVarRow) -> AppResult<String> {
    Ok(state.cipher.decrypt(
        &row.value_enc,
        &aad(table.aad_table(), &row.id, "value_enc"),
    )?)
}

/// Every variable, decrypted, ordered by key.
pub(crate) async fn decrypt_all(
    state: &AppState,
    table: EnvTable,
    app_id: &str,
) -> AppResult<Vec<EnvValue>> {
    rows(state, table, app_id)
        .await?
        .into_iter()
        .map(|row| {
            Ok(EnvValue {
                value: decrypt(state, table, &row)?,
                key: row.key,
                is_secret: row.is_secret,
                build: row.build,
            })
        })
        .collect()
}

/// Variables as the API shows them: secret values are never decrypted or returned.
pub(super) async fn views(
    state: &AppState,
    table: EnvTable,
    app_id: &str,
) -> AppResult<Vec<EnvVarView>> {
    rows(state, table, app_id)
        .await?
        .into_iter()
        .map(|row| {
            Ok(EnvVarView {
                value: if row.is_secret {
                    None
                } else {
                    Some(decrypt(state, table, &row)?)
                },
                key: row.key,
                is_secret: row.is_secret,
                build: row.build,
            })
        })
        .collect()
}
