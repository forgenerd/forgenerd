use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AppState;
use super::env::{self, EnvTable};
use crate::auth::AuthUser;
use crate::auth::crypto::aad;
use crate::db::models::{App, Deployment, Domain, Volume};
use crate::db::new_id;
use crate::deploy::routing::PublicNames;
use crate::deploy::{pipeline, routing};
use crate::error::{AppError, AppResult};
use crate::executor::{
    ContainerAction, ContainerHealth, compose_container_name, compose_project, volume_name,
};
use crate::validate;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list).post(create))
        .route("/{id}", get(show).patch(update).delete(remove))
        .route("/{id}/deployment", post(configure_deployment))
        .route("/{id}/deploy", post(deploy))
        .route("/{id}/webhook", get(webhook_info))
        .route("/{id}/webhook/rotate", post(rotate_webhook_secret))
        .route(
            "/{id}/preview-env",
            get(preview_env).patch(update_preview_env),
        )
        .route("/{id}/compose", get(compose_file))
        .route("/{id}/services", get(list_services))
        .route("/{id}/services/{service}", patch(update_service))
        .route("/{id}/services/{service}/logs", get(service_logs))
        .route("/{id}/services/{service}/{action}", post(service_control))
        .route("/{id}/certificates", get(certificates))
        .route("/{id}/stats", get(stats))
        .route("/{id}/logs", get(container_logs))
        .route("/{id}/{action}", post(control))
}

pub(super) async fn fetch_app(state: &AppState, id: &str) -> AppResult<App> {
    sqlx::query_as::<_, App>(concat!(
        "SELECT ",
        crate::app_columns!(),
        " FROM apps WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)
}

/// An app as shown on the status board: its public hostnames and latest deployment.
#[derive(Serialize)]
struct AppSummary {
    #[serde(flatten)]
    app: App,
    /// Hostnames the app is served on (default domain first); empty when not exposed.
    domains: Vec<String>,
    last_deployment: Option<Deployment>,
}

#[derive(Deserialize)]
struct ListQuery {
    /// `false` leaves out preview environments.
    #[serde(default = "yes")]
    previews: bool,
    /// Only the previews of this app.
    preview_of: Option<String>,
}

async fn list(
    _: AuthUser,
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Vec<AppSummary>>> {
    let apps = sqlx::query_as::<_, App>(concat!(
        "SELECT ",
        crate::app_columns!(),
        " FROM apps WHERE (?1 OR preview_of IS NULL) AND (?2 IS NULL OR preview_of = ?2) \
         ORDER BY name"
    ))
    .bind(query.previews)
    .bind(&query.preview_of)
    .fetch_all(&state.db)
    .await?;
    let domains: Vec<(String, String)> = sqlx::query_as(
        "SELECT app_id, hostname FROM domains WHERE redirect_to IS NULL ORDER BY hostname",
    )
    .fetch_all(&state.db)
    .await?;
    // Latest deployment per app (window function keeps it to one query).
    let latest = sqlx::query_as::<_, Deployment>(concat!(
        "SELECT ",
        crate::deployment_columns!(),
        " FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY app_id ORDER BY started_at DESC, id DESC) AS rn \
         FROM deployments) WHERE rn = 1"
    ))
    .fetch_all(&state.db)
    .await?;
    let mut by_app: std::collections::HashMap<String, Deployment> =
        latest.into_iter().map(|d| (d.app_id.clone(), d)).collect();
    let names = PublicNames::load(&state.db).await?;
    Ok(Json(
        apps.into_iter()
            .map(|app| AppSummary {
                domains: names.hostnames(
                    &app.name,
                    app.exposed,
                    &domains
                        .iter()
                        .filter(|(id, _)| *id == app.id)
                        .map(|(_, h)| h.clone())
                        .collect::<Vec<_>>(),
                ),
                last_deployment: by_app.remove(&app.id),
                app,
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct CreateApp {
    project_id: String,
    name: String,
    #[serde(default = "default_deploy_type")]
    deploy_type: String,
    image_name: Option<String>,
    git_repo_url: Option<String>,
    git_branch: Option<String>,
    build_method: Option<String>,
    /// Directory inside the repository to build from; empty = the root.
    build_dir: Option<String>,
    /// Access token (https) or private deploy key (ssh); stored encrypted.
    git_credential: Option<String>,
    compose_yaml: Option<String>,
    /// Compose service reachable by Caddy and other apps (alias = app name).
    compose_service: Option<String>,
    container_port: Option<i64>,
    healthcheck_path: Option<String>,
    /// Named Docker volumes to create with the app.
    volumes: Option<Vec<VolumeInput>>,
    /// Serve the app publicly (default). Without a root domain or custom domain there
    /// is nothing to serve it on yet.
    #[serde(default = "yes")]
    exposed: bool,
}

fn default_deploy_type() -> String {
    "draft".into()
}

fn validate_build_method(method: &str) -> AppResult<()> {
    if matches!(method, "dockerfile" | "railpack") {
        Ok(())
    } else {
        Err(AppError::validation(
            "build_method must be \"dockerfile\" or \"railpack\"",
        ))
    }
}

pub(super) fn check_compose_service(service: Option<&str>, services: &[String]) -> AppResult<()> {
    match service {
        Some(s) if !services.iter().any(|x| x == s) => Err(AppError::validation(format!(
            "compose_service `{s}` is not a service in compose_yaml"
        ))),
        _ => Ok(()),
    }
}

/// Previews need the git host's API (to find pull requests that closed while a webhook
/// was missed), which a deploy key can't call.
fn check_previews_credential(credential: Option<&str>) -> AppResult<()> {
    if credential.is_some_and(crate::docker::builder::is_ssh_key) {
        Err(AppError::validation(
            "previews need an access token instead of a deploy key; \
             replace the credential on the Deployments tab",
        ))
    } else {
        Ok(())
    }
}

/// The app's git credential, decrypted.
async fn stored_credential(state: &AppState, id: &str) -> AppResult<Option<String>> {
    let enc: Option<String> =
        sqlx::query_scalar("SELECT git_credential_enc FROM apps WHERE id = ?")
            .bind(id)
            .fetch_one(&state.db)
            .await?;
    Ok(enc
        .map(|enc| {
            state
                .cipher
                .decrypt(&enc, &aad("apps", id, "git_credential_enc"))
        })
        .transpose()?)
}

fn validate_credential(credential: &str) -> AppResult<()> {
    if credential.is_empty() || credential.len() > 16 * 1024 || credential.contains('\0') {
        Err(AppError::validation(
            "git_credential must be 1-16384 characters",
        ))
    } else {
        Ok(())
    }
}

async fn create(
    _: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<CreateApp>,
) -> AppResult<(StatusCode, Json<AppDetail>)> {
    let name = req.name.trim().to_ascii_lowercase();
    validate::app_name(&name)?;
    let port = req.container_port.unwrap_or(8080);
    validate::port(port)?;
    let health = req.healthcheck_path.unwrap_or_else(|| "/".into());
    validate::http_path(&health)?;

    let id = new_id();
    // Preserve the legacy API shorthand where the source field alone selected the
    // deployment method, while allowing an empty request to create a draft app.
    let deploy_type = if req.deploy_type == "draft" {
        if req.image_name.is_some() {
            "image"
        } else if req.git_repo_url.is_some() {
            "git"
        } else if req.compose_yaml.is_some() {
            "compose"
        } else {
            "draft"
        }
    } else {
        req.deploy_type.as_str()
    };
    let mut compose: (Option<String>, Option<String>) = (None, None);
    let (image, repo, branch, method, credential_enc, webhook_secret_enc) = match deploy_type {
        "draft" => (None, None, None, None, None, None),
        "compose" => {
            let yaml = req
                .compose_yaml
                .as_deref()
                .ok_or_else(|| AppError::validation("compose_yaml is required"))?;
            let services = validate::compose::check_raw(yaml)?;
            check_compose_service(req.compose_service.as_deref(), &services)?;
            compose = (Some(yaml.to_string()), req.compose_service.clone());
            (None, None, None, None, None, None)
        }
        "image" => {
            let image = req
                .image_name
                .as_deref()
                .map(str::trim)
                .ok_or_else(|| AppError::validation("image_name is required"))?;
            validate::image_ref(image)?;
            (Some(image.to_string()), None, None, None, None, None)
        }
        "git" => {
            let repo = req
                .git_repo_url
                .as_deref()
                .map(str::trim)
                .ok_or_else(|| AppError::validation("git_repo_url is required"))?;
            validate::git_url(repo)?;
            let branch = req.git_branch.as_deref().map_or("main", str::trim);
            validate::git_branch(branch)?;
            let method = req.build_method.as_deref().unwrap_or("dockerfile");
            validate_build_method(method)?;
            let credential = match req.git_credential.as_deref() {
                Some(c) => {
                    validate_credential(c)?;
                    Some(
                        state
                            .cipher
                            .encrypt(c, &aad("apps", &id, "git_credential_enc"))?,
                    )
                }
                None => None,
            };
            let secret = state.cipher.encrypt(
                &crate::auth::new_token(),
                &aad("apps", &id, "webhook_secret_enc"),
            )?;
            (
                None,
                Some(repo.to_string()),
                Some(branch.to_string()),
                Some(method.to_string()),
                credential,
                Some(secret),
            )
        }
        _ => {
            return Err(AppError::validation(
                "deploy_type must be \"draft\", \"image\", \"git\" or \"compose\"",
            ));
        }
    };

    let project: Option<String> = sqlx::query_scalar("SELECT id FROM projects WHERE id = ?")
        .bind(&req.project_id)
        .fetch_optional(&state.db)
        .await?;
    if project.is_none() {
        return Err(AppError::validation("project_id does not exist"));
    }
    if deploy_type == "compose" && req.volumes.is_some() {
        return Err(AppError::validation(
            "compose apps declare volumes in compose_yaml",
        ));
    }
    if let Some(volumes) = &req.volumes {
        let mut names = HashSet::new();
        let mut paths = HashSet::new();
        for volume in volumes {
            validate::name(&volume.name)?;
            validate::mount_path(&volume.mount_path)?;
            if !names.insert(&volume.name) || !paths.insert(&volume.mount_path) {
                return Err(AppError::validation(
                    "volume names and mount paths must be unique",
                ));
            }
        }
    }
    check_name_available(&state, &name, None).await?;
    let build_dir = match deploy_type {
        "git" => validate::build_dir(req.build_dir.as_deref().unwrap_or_default())?,
        _ => None,
    };

    sqlx::query(
        "INSERT INTO apps (id, project_id, name, resource_name, deploy_type, image_name, git_repo_url, \
         git_branch, build_method, build_dir, git_credential_enc, webhook_secret_enc, compose_yaml, \
         compose_service, container_port, healthcheck_path, exposed) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&req.project_id)
    .bind(&name)
    .bind(&name)
    .bind(deploy_type)
    .bind(image)
    .bind(repo)
    .bind(branch)
    .bind(method)
    .bind(&build_dir)
    .bind(credential_enc)
    .bind(webhook_secret_enc)
    .bind(compose.0)
    .bind(compose.1)
    .bind(port)
    .bind(&health)
    .bind(req.exposed)
    .execute(&state.db)
    .await?;
    if let Some(volumes) = &req.volumes {
        for volume in volumes {
            sqlx::query("INSERT INTO volumes (id, app_id, name, mount_path) VALUES (?, ?, ?, ?)")
                .bind(new_id())
                .bind(&id)
                .bind(&volume.name)
                .bind(&volume.mount_path)
                .execute(&state.db)
                .await?;
        }
    }
    Ok((StatusCode::CREATED, Json(detail(&state, &id).await?)))
}

#[derive(Deserialize)]
struct DeploymentConfig {
    deploy_type: String,
    image_name: Option<String>,
    git_repo_url: Option<String>,
    git_branch: Option<String>,
    build_method: Option<String>,
    /// Directory inside the repository to build from; empty = the root.
    build_dir: Option<String>,
    git_credential: Option<String>,
    compose_yaml: Option<String>,
    compose_service: Option<String>,
}

/// Configure or switch the source used by the next deployment. Keeping this separate from
/// the general app settings lets a newly-created draft remain source-free until the user
/// chooses a deployment method in the Deployments tab.
async fn configure_deployment(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<DeploymentConfig>,
) -> AppResult<Json<UpdateResponse>> {
    let app = fetch_app(&state, &id).await?;
    if app.preview_of.is_some() {
        return Err(AppError::validation(
            "a preview deploys its pull request; change the app it previews",
        ));
    }
    let target = req.deploy_type.as_str();
    if !matches!(target, "draft" | "image" | "git" | "compose") {
        return Err(AppError::validation(
            "deploy_type must be \"draft\", \"image\", \"git\" or \"compose\"",
        ));
    }

    let image = if target == "image" {
        let image = req
            .image_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AppError::validation("image_name is required"))?;
        validate::image_ref(image)?;
        Some(image.to_string())
    } else {
        None
    };

    let build_dir = match target {
        "git" => validate::build_dir(req.build_dir.as_deref().unwrap_or_default())?,
        _ => None,
    };
    // Keep the app's webhook secret across method changes: git hosts and CI jobs are
    // configured with it.
    let existing_secret: Option<String> =
        sqlx::query_scalar("SELECT webhook_secret_enc FROM apps WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.db)
            .await?;
    let (repo, branch, method, credential_enc, webhook_secret_enc) = if target == "git" {
        let repo = req
            .git_repo_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AppError::validation("git_repo_url is required"))?;
        validate::git_url(repo)?;
        let branch = req
            .git_branch
            .as_deref()
            .unwrap_or("main")
            .trim()
            .to_string();
        validate::git_branch(&branch)?;
        let method = req
            .build_method
            .as_deref()
            .unwrap_or("dockerfile")
            .to_string();
        validate_build_method(&method)?;
        if app.previews_enabled {
            let credential = match req
                .git_credential
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                Some(credential) => Some(credential.to_string()),
                None if app.deploy_type == "git" => stored_credential(&state, &id).await?,
                None => None,
            };
            check_previews_credential(credential.as_deref())?;
        }
        let credential_enc = match req
            .git_credential
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            Some(credential) => {
                validate_credential(credential)?;
                Some(
                    state
                        .cipher
                        .encrypt(credential, &aad("apps", &id, "git_credential_enc"))?,
                )
            }
            None if app.deploy_type == "git" => {
                sqlx::query_scalar("SELECT git_credential_enc FROM apps WHERE id = ?")
                    .bind(&id)
                    .fetch_one(&state.db)
                    .await?
            }
            None => None,
        };
        let webhook_secret_enc = match existing_secret {
            Some(enc) => enc,
            None => state.cipher.encrypt(
                &crate::auth::new_token(),
                &aad("apps", &id, "webhook_secret_enc"),
            )?,
        };
        (
            Some(repo.to_string()),
            Some(branch),
            Some(method),
            credential_enc,
            Some(webhook_secret_enc),
        )
    } else {
        (None, None, None, None, existing_secret)
    };

    let (compose_yaml, compose_service) = if target == "compose" {
        let yaml = req
            .compose_yaml
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| AppError::validation("compose_yaml is required"))?;
        let services = validate::compose::check_raw(yaml)?;
        let service = req
            .compose_service
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        check_compose_service(service, &services)?;
        (Some(yaml.to_string()), service.map(str::to_string))
    } else {
        (None, None)
    };

    sqlx::query(
        "UPDATE apps SET deploy_type = ?, image_name = ?, git_repo_url = ?, git_branch = ?, \
         build_method = ?, build_dir = ?, git_credential_enc = ?, webhook_secret_enc = ?, \
         compose_yaml = ?, compose_service = ?, previews_enabled = previews_enabled AND ? = 'git', \
         updated_at = CURRENT_TIMESTAMP WHERE id = ?",
    )
    .bind(target)
    .bind(image)
    .bind(repo)
    .bind(branch)
    .bind(method)
    .bind(&build_dir)
    .bind(credential_enc)
    .bind(webhook_secret_enc)
    .bind(compose_yaml)
    .bind(compose_service)
    .bind(target)
    .bind(&id)
    .execute(&state.db)
    .await?;

    Ok(Json(UpdateResponse {
        detail: detail(&state, &id).await?,
        redeploy_required: app.active_deployment_id.is_some(),
    }))
}

/// Whether `name` can be given to a new app, or to app `except` on rename. A name is taken
/// while another app uses it as its name or as its Docker resource name (kept after a
/// rename). It would also default to `<name>.<root>`: refuse when the panel already uses
/// that hostname (an app domain would silently take precedence otherwise).
pub(super) async fn check_name_available(
    state: &AppState,
    name: &str,
    except: Option<&str>,
) -> AppResult<()> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT name FROM apps WHERE (name = ?1 OR resource_name = ?1) AND id != COALESCE(?2, '')",
    )
    .bind(name)
    .bind(except)
    .fetch_optional(&state.db)
    .await?;
    if let Some(owner) = owner {
        return Err(AppError::Conflict(if owner == name {
            format!("an app named {name} already exists")
        } else {
            format!("{name} still names the containers and volumes of app {owner}")
        }));
    }
    let candidate = PublicNames::load(&state.db).await?.candidate(name);
    let panel = routing::panel_domain(&state.db).await?;
    match candidate {
        Some(h) if panel.as_deref() == Some(h.as_str()) => Err(AppError::Conflict(format!(
            "{h} is the panel domain; choose another app name"
        ))),
        _ => Ok(()),
    }
}

#[derive(Serialize)]
pub(super) struct AppDetail {
    #[serde(flatten)]
    pub(super) app: App,
    /// `<name>.<root_domain>` when a root domain is set and nothing else claims it.
    /// Served only while the app is exposed.
    default_domain: Option<String>,
    /// Custom domains, in addition to the default one.
    domains: Vec<Domain>,
    env: Vec<env::EnvVarView>,
    volumes: Vec<Volume>,
    deployments: Vec<Deployment>,
}

pub(super) async fn detail(state: &AppState, id: &str) -> AppResult<AppDetail> {
    let app = fetch_app(state, id).await?;
    let domains = sqlx::query_as::<_, Domain>(
        "SELECT id, hostname, force_https, redirect_to, created_at FROM domains \
         WHERE app_id = ? ORDER BY hostname",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let env = env::views(state, EnvTable::App, id).await?;
    let volumes = sqlx::query_as::<_, Volume>(
        "SELECT id, name, mount_path FROM volumes WHERE app_id = ? ORDER BY name",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let deployments = sqlx::query_as::<_, Deployment>(concat!(
        "SELECT ",
        crate::deployment_columns!(),
        " FROM deployments WHERE app_id = ? ORDER BY started_at DESC, id DESC LIMIT 10"
    ))
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let default_domain = PublicNames::load(&state.db).await?.default_for(&app.name);
    Ok(AppDetail {
        app,
        default_domain,
        domains,
        env,
        volumes,
        deployments,
    })
}

async fn show(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<AppDetail>> {
    Ok(Json(detail(&state, &id).await?))
}

fn yes() -> bool {
    true
}

/// Distinguishes an absent field (`None`) from an explicit `null` (`Some(None)`).
fn present<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct DomainInput {
    hostname: String,
    #[serde(default = "yes")]
    force_https: bool,
    /// 301-redirect to this hostname of the same app instead of serving it.
    #[serde(default)]
    redirect_to: Option<String>,
}

/// A validated domain, ready to store.
struct DomainRow {
    hostname: String,
    force_https: bool,
    redirect_to: Option<String>,
}

#[derive(Deserialize)]
struct BasicAuthInput {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct VolumeInput {
    name: String,
    mount_path: String,
}

/// Absent fields are unchanged. `env` upserts keys (`null` deletes a key); `domains` and
/// `volumes` replace the whole set.
#[derive(Deserialize)]
struct UpdateApp {
    /// Rename the app: moves its default domain to `<name>.<root_domain>` (Caddy issues
    /// a certificate for it) and its internal hostname. Docker resources keep their names.
    name: Option<String>,
    image_name: Option<String>,
    git_repo_url: Option<String>,
    git_branch: Option<String>,
    build_method: Option<String>,
    /// Directory inside the repository to build from; empty = the root.
    build_dir: Option<String>,
    /// `null` removes the stored credential.
    #[serde(default, deserialize_with = "present")]
    git_credential: Option<Option<String>>,
    compose_yaml: Option<String>,
    /// `null` keeps the whole stack private.
    #[serde(default, deserialize_with = "present")]
    compose_service: Option<Option<String>>,
    container_port: Option<i64>,
    healthcheck_path: Option<String>,
    env: Option<env::EnvPatch>,
    domains: Option<Vec<DomainInput>>,
    volumes: Option<Vec<VolumeInput>>,
    /// Serve the app publicly; `false` removes every public route, keeping the domains.
    exposed: Option<bool>,
    /// `null` removes the limit. Image and git apps only; compose apps set limits in
    /// their compose file.
    #[serde(default, deserialize_with = "present")]
    memory_limit_mb: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    cpu_limit: Option<Option<f64>>,
    /// `null` restores the default.
    #[serde(default, deserialize_with = "present")]
    health_timeout_secs: Option<Option<i64>>,
    /// Run before each new version takes traffic; `null` or blank removes it. Image and
    /// git apps only.
    #[serde(default, deserialize_with = "present")]
    release_command: Option<Option<String>>,
    /// Require a username and password on every public hostname; `null` removes it.
    #[serde(default, deserialize_with = "present")]
    basic_auth: Option<Option<BasicAuthInput>>,
    /// Git apps: deploy a preview of each pull request from the same repository.
    /// Turning it off keeps existing previews until their pull requests close.
    previews_enabled: Option<bool>,
    /// Git apps: previews at a time, 1-20. Lowering it keeps existing previews.
    max_previews: Option<i64>,
}

#[derive(Serialize)]
struct UpdateResponse {
    #[serde(flatten)]
    detail: AppDetail,
    /// Container config changed: the running version keeps the old config until redeployed.
    redeploy_required: bool,
}

async fn update(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateApp>,
) -> AppResult<Json<UpdateResponse>> {
    // A rename republishes the internal alias of the running container: keep
    // deployments of this app out until it is done.
    let lock = state.deploy_locks.get(&id);
    let _guard = match req.name {
        Some(_) => Some(lock.lock().await),
        None => None,
    };
    let app = fetch_app(&state, &id).await?;

    // Validate everything before writing anything.
    if app.preview_of.is_some()
        && (req.name.is_some()
            || req.git_repo_url.is_some()
            || req.git_branch.is_some()
            || req.basic_auth.is_some()
            || req.previews_enabled.is_some()
            || req.max_previews.is_some())
    {
        return Err(AppError::validation(
            "a preview takes its name and branch from its pull request and its password \
             from the app it previews",
        ));
    }
    if let Some(max) = req.max_previews {
        validate::max_previews(max)?;
    }
    // Turning previews on, or changing the credential while they are on.
    if req.previews_enabled.unwrap_or(app.previews_enabled)
        && (req.previews_enabled == Some(true) || matches!(req.git_credential, Some(Some(_))))
    {
        let credential = match &req.git_credential {
            Some(credential) => credential.clone(),
            None => stored_credential(&state, &id).await?,
        };
        check_previews_credential(credential.as_deref())?;
    }
    if (req.previews_enabled == Some(true) || req.max_previews.is_some())
        && app.deploy_type != "git"
    {
        return Err(AppError::validation(
            "previews are available for git apps only",
        ));
    }
    let rename = req
        .name
        .as_deref()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| *n != app.name);
    if let Some(name) = &rename {
        validate::app_name(name)?;
        check_name_available(&state, name, Some(&id)).await?;
    }
    let image = req.image_name.as_deref().map(str::trim);
    if let Some(image) = image {
        if app.deploy_type != "image" {
            return Err(AppError::validation(
                "image_name only applies to image apps",
            ));
        }
        validate::image_ref(image)?;
    }
    let is_git = app.deploy_type == "git";
    if (req.git_repo_url.is_some()
        || req.git_branch.is_some()
        || req.build_method.is_some()
        || req.build_dir.is_some()
        || req.git_credential.is_some())
        && !is_git
    {
        return Err(AppError::validation("git settings only apply to git apps"));
    }
    let repo = req.git_repo_url.as_deref().map(str::trim);
    if let Some(repo) = repo {
        validate::git_url(repo)?;
    }
    let branch = req.git_branch.as_deref().map(str::trim);
    if let Some(branch) = branch {
        validate::git_branch(branch)?;
    }
    if let Some(method) = &req.build_method {
        validate_build_method(method)?;
    }
    let build_dir = req
        .build_dir
        .as_deref()
        .map(validate::build_dir)
        .transpose()?;
    if let Some(Some(credential)) = &req.git_credential {
        validate_credential(credential)?;
    }
    let is_compose = app.deploy_type == "compose";
    if (req.compose_yaml.is_some() || req.compose_service.is_some()) && !is_compose {
        return Err(AppError::validation(
            "compose settings only apply to compose apps",
        ));
    }
    if is_compose && (req.compose_yaml.is_some() || req.compose_service.is_some()) {
        let yaml = match &req.compose_yaml {
            Some(yaml) => yaml.clone(),
            None => sqlx::query_scalar::<_, Option<String>>(
                "SELECT compose_yaml FROM apps WHERE id = ?",
            )
            .bind(&id)
            .fetch_one(&state.db)
            .await?
            .unwrap_or_default(),
        };
        let services = validate::compose::check_raw(&yaml)?;
        let service = match &req.compose_service {
            Some(s) => s.clone(),
            None => app.compose_service.clone(),
        };
        check_compose_service(service.as_deref(), &services)?;
    }
    if is_compose && req.volumes.is_some() {
        return Err(AppError::validation(
            "compose apps declare volumes in compose_yaml",
        ));
    }
    if let Some(port) = req.container_port {
        validate::port(port)?;
    }
    if let Some(path) = &req.healthcheck_path {
        validate::http_path(path)?;
    }
    if (req.memory_limit_mb.is_some() || req.cpu_limit.is_some()) && is_compose {
        return Err(AppError::validation(
            "compose apps set resource limits per service (PATCH /apps/{id}/services/{service})",
        ));
    }
    if let Some(Some(mb)) = req.memory_limit_mb {
        validate::memory_limit_mb(mb)?;
    }
    if let Some(Some(cpus)) = req.cpu_limit {
        validate::cpu_limit(cpus)?;
    }
    if let Some(Some(secs)) = req.health_timeout_secs {
        validate::health_timeout_secs(secs)?;
    }
    if req.release_command.is_some() && is_compose {
        return Err(AppError::validation(
            "compose apps run setup steps from their compose file",
        ));
    }
    let release_command = req.release_command.as_ref().map(|command| {
        command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
    });
    if let Some(Some(command)) = &release_command {
        validate::shell_command("release_command", command)?;
    }
    if let Some(patch) = &req.env {
        env::validate_patch(patch)?;
    }
    let domains = match &req.domains {
        Some(list) => {
            let name = rename.as_deref().unwrap_or(&app.name);
            Some(normalize_domains(&state, &app.id, name, list).await?)
        }
        None => None,
    };
    let basic_auth = match &req.basic_auth {
        Some(Some(input)) => {
            let username = input.username.trim().to_string();
            validate::basic_auth(&username, &input.password)?;
            Some(Some((
                username,
                hash_basic_auth(input.password.clone()).await?,
            )))
        }
        Some(None) => Some(None),
        None => None,
    };
    if let Some(volumes) = &req.volumes {
        let mut names = HashSet::new();
        let mut paths = HashSet::new();
        for v in volumes {
            validate::name(&v.name)?;
            validate::mount_path(&v.mount_path)?;
            if !names.insert(&v.name) || !paths.insert(&v.mount_path) {
                return Err(AppError::validation(
                    "volume names and mount paths must be unique",
                ));
            }
        }
    }

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "UPDATE apps SET name = COALESCE(?, name), image_name = COALESCE(?, image_name), \
         container_port = COALESCE(?, container_port), \
         healthcheck_path = COALESCE(?, healthcheck_path), exposed = COALESCE(?, exposed), \
         previews_enabled = COALESCE(?, previews_enabled), \
         max_previews = COALESCE(?, max_previews), updated_at = CURRENT_TIMESTAMP \
         WHERE id = ?",
    )
    .bind(&rename)
    .bind(image)
    .bind(req.container_port)
    .bind(&req.healthcheck_path)
    .bind(req.exposed)
    .bind(req.previews_enabled)
    .bind(req.max_previews)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    if let Some(mb) = req.memory_limit_mb {
        sqlx::query("UPDATE apps SET memory_limit_mb = ? WHERE id = ?")
            .bind(mb)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(cpus) = req.cpu_limit {
        sqlx::query("UPDATE apps SET cpu_limit = ? WHERE id = ?")
            .bind(cpus)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(secs) = req.health_timeout_secs {
        sqlx::query("UPDATE apps SET health_timeout_secs = ? WHERE id = ?")
            .bind(secs)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(auth) = &basic_auth {
        let (user, hash) = auth.clone().unzip();
        sqlx::query("UPDATE apps SET basic_auth_user = ?, basic_auth_hash = ? WHERE id = ?")
            .bind(user)
            .bind(hash)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(command) = &release_command {
        sqlx::query("UPDATE apps SET release_command = ? WHERE id = ?")
            .bind(command)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if is_compose {
        if let Some(yaml) = &req.compose_yaml {
            sqlx::query("UPDATE apps SET compose_yaml = ? WHERE id = ?")
                .bind(yaml)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(service) = &req.compose_service {
            sqlx::query("UPDATE apps SET compose_service = ? WHERE id = ?")
                .bind(service)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
        }
    }
    if is_git {
        sqlx::query(
            "UPDATE apps SET git_repo_url = COALESCE(?, git_repo_url), \
             git_branch = COALESCE(?, git_branch), build_method = COALESCE(?, build_method) \
             WHERE id = ?",
        )
        .bind(repo)
        .bind(branch)
        .bind(&req.build_method)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        if let Some(dir) = &build_dir {
            sqlx::query("UPDATE apps SET build_dir = ? WHERE id = ?")
                .bind(dir)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(credential) = &req.git_credential {
            let enc = credential
                .as_deref()
                .map(|c| {
                    state
                        .cipher
                        .encrypt(c, &aad("apps", &id, "git_credential_enc"))
                })
                .transpose()?;
            sqlx::query("UPDATE apps SET git_credential_enc = ? WHERE id = ?")
                .bind(enc)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
        }
    }

    if let Some(patch) = &req.env {
        env::apply_patch(&mut tx, &state, EnvTable::App, &id, patch).await?;
    }

    if let Some(domains) = &domains {
        sqlx::query("DELETE FROM domains WHERE app_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        for d in domains {
            sqlx::query(
                "INSERT INTO domains (id, app_id, hostname, force_https, redirect_to) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(new_id())
            .bind(&id)
            .bind(&d.hostname)
            .bind(d.force_https)
            .bind(&d.redirect_to)
            .execute(&mut *tx)
            .await?;
        }
    } else if let Some(name) = &rename {
        // Domains that redirect to the default domain follow it to its new name.
        let names = PublicNames::load(&state.db).await?;
        if let (Some(old), Some(new)) = (names.candidate(&app.name), names.candidate(name)) {
            sqlx::query("UPDATE domains SET redirect_to = ? WHERE app_id = ? AND redirect_to = ?")
                .bind(new)
                .bind(&id)
                .bind(old)
                .execute(&mut *tx)
                .await?;
        }
    }

    if let Some(volumes) = &req.volumes {
        sqlx::query("DELETE FROM volumes WHERE app_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        for v in volumes {
            sqlx::query("INSERT INTO volumes (id, app_id, name, mount_path) VALUES (?, ?, ?, ?)")
                .bind(new_id())
                .bind(&id)
                .bind(&v.name)
                .bind(&v.mount_path)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;

    let parent_synced =
        (rename.is_some() || domains.is_some() || req.exposed.is_some() || basic_auth.is_some())
            && app.active_deployment_id.is_some();
    if parent_synced {
        routing::sync_node(&state, &app.node_id).await?;
    }
    if basic_auth.is_some() {
        // Previews sit behind this app's password.
        let nodes: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT node_id FROM apps \
             WHERE preview_of = ? AND active_deployment_id IS NOT NULL",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await?;
        for node in nodes {
            if !(parent_synced && node == app.node_id) {
                routing::sync_node(&state, &node).await?;
            }
        }
    }
    // Other apps reach this one by name: move the running container's alias now.
    // Should that fail, the next deployment publishes it.
    let mut alias_stale = false;
    if let (Some(name), Some(container)) = (&rename, &app.active_container_id) {
        let executor = state.registry.get(&app.node_id)?;
        if let Err(err) = executor.publish_alias(container, name).await {
            tracing::warn!(app = %name, error = %err, "could not move the internal hostname");
            alias_stale = true;
        }
    }
    let redeploy_required = alias_stale
        || (app.active_deployment_id.is_some()
            && (req.image_name.is_some()
                || req.container_port.is_some()
                || req.healthcheck_path.is_some()
                || req.memory_limit_mb.is_some()
                || req.cpu_limit.is_some()
                || req.env.is_some()
                || req.volumes.is_some()
                || req.git_repo_url.is_some()
                || req.git_branch.is_some()
                || req.build_method.is_some()
                || req.build_dir.is_some()
                || req.compose_yaml.is_some()
                || req.compose_service.is_some()));
    Ok(Json(UpdateResponse {
        detail: detail(&state, &id).await?,
        redeploy_required,
    }))
}

async fn normalize_domains(
    state: &AppState,
    app_id: &str,
    app_name: &str,
    list: &[DomainInput],
) -> AppResult<Vec<DomainRow>> {
    let panel = routing::panel_domain(&state.db).await?;
    let names = PublicNames::load(&state.db).await?;
    let others: Vec<String> = sqlx::query_scalar("SELECT name FROM apps WHERE id != ?")
        .bind(app_id)
        .fetch_all(&state.db)
        .await?;
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(list.len());
    for d in list {
        let hostname = d.hostname.trim().to_ascii_lowercase();
        validate::hostname(&hostname)?;
        if panel.as_deref() == Some(hostname.as_str()) {
            return Err(AppError::Conflict(format!(
                "{hostname} is the panel domain"
            )));
        }
        if let Some(owner) = others
            .iter()
            .find(|n| names.candidate(n).as_deref() == Some(hostname.as_str()))
        {
            return Err(AppError::Conflict(format!(
                "{hostname} is the default domain of app {owner}"
            )));
        }
        if !seen.insert(hostname.clone()) {
            return Err(AppError::validation(format!("duplicate domain {hostname}")));
        }
        let redirect_to = d
            .redirect_to
            .as_deref()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty());
        out.push(DomainRow {
            hostname,
            force_https: d.force_https,
            redirect_to,
        });
    }
    // A redirect points at a hostname this app serves itself: never another redirect,
    // so there are no chains or loops.
    let default = names.candidate(app_name);
    for d in &out {
        let Some(target) = &d.redirect_to else {
            continue;
        };
        let served = default.as_deref() == Some(target.as_str())
            || out
                .iter()
                .any(|o| o.hostname == *target && o.redirect_to.is_none());
        if !served {
            return Err(AppError::validation(format!(
                "{} can only redirect to the default domain or a domain of this app that is not itself a redirect",
                d.hostname
            )));
        }
    }
    Ok(out)
}

/// bcrypt, the only hash Caddy's basic auth accepts. Hashing is deliberately slow, so
/// it runs off the async runtime.
async fn hash_basic_auth(password: String) -> AppResult<String> {
    tokio::task::spawn_blocking(move || bcrypt::hash(password, bcrypt::DEFAULT_COST))
        .await
        .map_err(|e| AppError::Internal(e.into()))?
        .map_err(|e| AppError::Internal(e.into()))
}

#[derive(Deserialize)]
struct RemoveQuery {
    #[serde(default)]
    remove_volumes: bool,
}

async fn remove(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<RemoveQuery>,
) -> AppResult<axum::http::StatusCode> {
    delete_app(&state, &id, query.remove_volumes).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Delete an app with its containers and logs. Its previews go first, always with their
/// volumes: they only ever hold preview data.
pub(crate) async fn delete_app(state: &AppState, id: &str, remove_volumes: bool) -> AppResult<()> {
    let previews: Vec<String> = sqlx::query_scalar("SELECT id FROM apps WHERE preview_of = ?")
        .bind(id)
        .fetch_all(&state.db)
        .await?;
    for preview in previews {
        delete_one(state, &preview, true).await?;
    }
    delete_one(state, id, remove_volumes).await
}

async fn delete_one(state: &AppState, id: &str, remove_volumes: bool) -> AppResult<()> {
    // Wait for any running deployment of this app to finish first.
    let lock = state.deploy_locks.get(id);
    let _guard = lock.lock().await;
    let app = fetch_app(state, id).await?;
    let executor = state.registry.get(&app.node_id)?;

    let volumes: Vec<String> = sqlx::query_scalar("SELECT name FROM volumes WHERE app_id = ?")
        .bind(id)
        .fetch_all(&state.db)
        .await?;
    let logs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT log_path FROM deployments WHERE app_id = ?")
            .bind(id)
            .fetch_all(&state.db)
            .await?;

    if app.deploy_type == "compose" {
        // `down` also removes the project's networks (and volumes when requested).
        executor
            .remove_compose(&compose_project(&app.resource_name), remove_volumes)
            .await?;
    } else if let Some(container) = &app.active_container_id {
        executor.remove_container(container).await?;
    }
    sqlx::query("DELETE FROM apps WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await?;
    routing::sync_node(state, &app.node_id).await?;

    if remove_volumes && app.deploy_type != "compose" {
        let names: Vec<String> = volumes
            .iter()
            .map(|v| volume_name(&app.resource_name, v))
            .collect();
        executor.remove_volumes(&names).await?;
    }
    for path in logs.into_iter().flatten() {
        let _ = tokio::fs::remove_file(path).await;
    }
    Ok(())
}

/// The app whose preview variables are read or changed: a git app that is not a preview.
async fn preview_parent(state: &AppState, id: &str) -> AppResult<App> {
    let app = fetch_app(state, id).await?;
    if app.deploy_type != "git" || app.preview_of.is_some() {
        return Err(AppError::validation(
            "previews are available for git apps only",
        ));
    }
    Ok(app)
}

async fn preview_env(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<env::EnvVarView>>> {
    let app = preview_parent(&state, &id).await?;
    Ok(Json(
        env::views(&state, EnvTable::PreviewTemplate, &app.id).await?,
    ))
}

/// Changes apply to previews created afterwards; existing previews keep their variables.
async fn update_preview_env(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(patch): Json<env::EnvPatch>,
) -> AppResult<Json<Vec<env::EnvVarView>>> {
    let app = preview_parent(&state, &id).await?;
    env::validate_patch(&patch)?;
    let mut tx = state.db.begin().await?;
    env::apply_patch(&mut tx, &state, EnvTable::PreviewTemplate, &app.id, &patch).await?;
    tx.commit().await?;
    Ok(Json(
        env::views(&state, EnvTable::PreviewTemplate, &app.id).await?,
    ))
}

#[derive(Serialize)]
struct DeployResponse {
    deployment_id: String,
}

async fn deploy(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<(StatusCode, Json<DeployResponse>)> {
    let app = fetch_app(&state, &id).await?;
    let deployment_id = pipeline::enqueue(&state, &app, pipeline::Trigger::Build).await?;
    Ok((StatusCode::ACCEPTED, Json(DeployResponse { deployment_id })))
}

async fn control(
    _: AuthUser,
    State(state): State<AppState>,
    Path((id, action)): Path<(String, String)>,
) -> AppResult<Json<App>> {
    let (action, status) = match action.as_str() {
        "start" => (ContainerAction::Start, "running"),
        "stop" => (ContainerAction::Stop, "stopped"),
        "restart" => (ContainerAction::Restart, "running"),
        _ => return Err(AppError::NotFound),
    };
    // Self-healing holds this while it checks and acts, so it can never undo this action.
    let lock = state.container_locks.get(&id);
    let _guard = lock.lock().await;
    let app = fetch_app(&state, &id).await?;
    if app.active_deployment_id.is_none() {
        return Err(AppError::Conflict("app has no deployed container".into()));
    }
    // A finishing deployment sets the app running again and would silently undo this.
    // New deployments queued after this check are a later request and win, as intended.
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM deployments WHERE app_id = ? AND status IN ('queued', 'building')",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await?;
    if pending > 0 {
        return Err(AppError::Conflict(
            "a deployment is in progress; wait for it to finish".into(),
        ));
    }
    let executor = state.registry.get(&app.node_id)?;
    // Compose apps: every container of the stack. Others: the active container.
    let containers: Vec<String> = if app.deploy_type == "compose" {
        executor
            .list_managed_containers()
            .await?
            .into_iter()
            .filter(|c| c.app_id == app.id)
            .map(|c| c.id)
            .collect()
    } else {
        app.active_container_id.clone().into_iter().collect()
    };
    for container in &containers {
        executor.set_container_state(container, action).await?;
    }
    sqlx::query("UPDATE apps SET status = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?")
        .bind(status)
        .bind(&id)
        .execute(&state.db)
        .await?;
    Ok(Json(fetch_app(&state, &id).await?))
}

#[derive(Serialize)]
struct WebhookInfo {
    /// Git apps: the push webhook, appended to the panel's public URL, e.g.
    /// `https://panel.example.com/webhooks/git/<id>`.
    path: Option<String>,
    /// Deploy hook for CI: `POST` with `Authorization: Bearer <secret>`.
    deploy_path: String,
    secret: String,
    branch: Option<String>,
}

/// The app's webhook secret: the git push webhook's secret (GitHub/Gitea: HMAC-SHA256
/// "secret"; GitLab: "secret token") and the deploy hook's bearer token. Apps created
/// before deploy hooks existed get a secret on first request.
async fn webhook_info(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<WebhookInfo>> {
    let app = webhook_app(&state, &id).await?;
    // Only fills a missing secret, so concurrent requests agree on one.
    sqlx::query(
        "UPDATE apps SET webhook_secret_enc = ? WHERE id = ? AND webhook_secret_enc IS NULL",
    )
    .bind(new_webhook_secret(&state, &id)?)
    .bind(&id)
    .execute(&state.db)
    .await?;
    Ok(Json(webhook_view(&state, app).await?))
}

/// Replace the app's webhook secret: the git host's webhook and CI jobs using the old one
/// are refused until they are given the new one.
async fn rotate_webhook_secret(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<WebhookInfo>> {
    let app = webhook_app(&state, &id).await?;
    sqlx::query("UPDATE apps SET webhook_secret_enc = ? WHERE id = ?")
        .bind(new_webhook_secret(&state, &id)?)
        .bind(&id)
        .execute(&state.db)
        .await?;
    tracing::info!(app_id = %id, "webhook secret rotated");
    Ok(Json(webhook_view(&state, app).await?))
}

/// An app that can have webhooks: any with a deployment method.
async fn webhook_app(state: &AppState, id: &str) -> AppResult<App> {
    let app = fetch_app(state, id).await?;
    if app.deploy_type == "draft" {
        return Err(AppError::validation("choose a deployment method first"));
    }
    if app.preview_of.is_some() {
        return Err(AppError::validation(
            "a preview deploys from the webhook of the app it previews",
        ));
    }
    Ok(app)
}

fn new_webhook_secret(state: &AppState, id: &str) -> AppResult<String> {
    Ok(state.cipher.encrypt(
        &crate::auth::new_token(),
        &aad("apps", id, "webhook_secret_enc"),
    )?)
}

async fn webhook_view(state: &AppState, app: App) -> AppResult<WebhookInfo> {
    let enc: String = sqlx::query_scalar("SELECT webhook_secret_enc FROM apps WHERE id = ?")
        .bind(&app.id)
        .fetch_one(&state.db)
        .await?;
    let secret = state
        .cipher
        .decrypt(&enc, &aad("apps", &app.id, "webhook_secret_enc"))?;
    Ok(WebhookInfo {
        path: (app.deploy_type == "git").then(|| format!("/webhooks/git/{}", app.id)),
        deploy_path: format!("/webhooks/deploy/{}", app.id),
        secret,
        branch: app.git_branch,
    })
}

/// WebSocket: live stdout/stderr of the app's active container.
async fn container_logs(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    ws: axum::extract::WebSocketUpgrade,
) -> AppResult<axum::response::Response> {
    super::ws::check_origin(&headers)?;
    let app = fetch_app(&state, &id).await?;
    let container = app
        .active_container_id
        .ok_or_else(|| AppError::Conflict("app has no deployed container".into()))?;
    let lines = state
        .registry
        .get(&app.node_id)?
        .stream_logs(&container)
        .await?;
    Ok(ws.on_upgrade(move |socket| super::ws::forward_lines(socket, lines)))
}

#[derive(Serialize)]
struct ComposeServiceView {
    name: String,
    container_name: String,
    image: Option<String>,
    environment: Vec<ComposeEnvironmentView>,
    volumes: Vec<String>,
    ports: Vec<String>,
    depends_on: Vec<String>,
    /// From `mem_limit` (or `deploy.resources.limits.memory`), in MiB.
    memory_limit_mb: Option<i64>,
    /// From `cpus` (or `deploy.resources.limits.cpus`).
    cpu_limit: Option<f64>,
    present: bool,
    running: bool,
    restarting: bool,
    restart_count: i64,
    health: Option<String>,
    exposed: bool,
}

#[derive(Serialize, Clone)]
struct ComposeEnvironmentView {
    key: String,
    value: Option<String>,
}

struct ComposeServiceConfig {
    image: Option<String>,
    environment: Vec<ComposeEnvironmentView>,
    volumes: Vec<String>,
    ports: Vec<String>,
    depends_on: Vec<String>,
    memory_limit_mb: Option<i64>,
    cpu_limit: Option<f64>,
}

struct ComposeDocument {
    document: Value,
    services: Vec<String>,
    yaml: String,
}

async fn compose_document(state: &AppState, app: &App) -> AppResult<ComposeDocument> {
    if app.deploy_type != "compose" {
        return Err(AppError::validation("services only apply to compose apps"));
    }
    let yaml: Option<String> = sqlx::query_scalar("SELECT compose_yaml FROM apps WHERE id = ?")
        .bind(&app.id)
        .fetch_one(&state.db)
        .await?;
    let yaml = yaml.ok_or_else(|| AppError::validation("compose app has no compose file"))?;
    let services = validate::compose::check_raw(&yaml)?;
    Ok(ComposeDocument {
        document: validate::compose::parse(&yaml)?,
        services,
        yaml,
    })
}

fn list_values(service: &Value, key: &str) -> Vec<String> {
    let Some(value) = service.get(key) else {
        return vec![];
    };
    match value {
        Value::Array(values) => values.iter().filter_map(display_value).collect(),
        Value::Object(values) => values.keys().cloned().collect(),
        _ => vec![],
    }
}

fn display_value(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Object(value) => {
            let source = value.get("source").and_then(Value::as_str);
            let target = value.get("target").and_then(Value::as_str);
            match (source, target) {
                (Some(source), Some(target)) => Some(format!(
                    "{source}:{target}{}",
                    if value.get("read_only").and_then(Value::as_bool) == Some(true) {
                        ":ro"
                    } else {
                        ""
                    }
                )),
                _ => serde_json::to_string(value).ok(),
            }
        }
        _ => None,
    }
}

fn environment_entries(service: &Value) -> Vec<ComposeEnvironmentView> {
    let Some(value) = service.get("environment") else {
        return vec![];
    };
    let mut entries = match value {
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| ComposeEnvironmentView {
                key: key.clone(),
                value: value.as_str().map(String::from),
            })
            .collect(),
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| {
                let (key, value) = value
                    .split_once('=')
                    .map_or((value, None), |(key, value)| (key, Some(value.to_string())));
                ComposeEnvironmentView {
                    key: key.to_string(),
                    value,
                }
            })
            .collect(),
        _ => vec![],
    };
    entries.sort_by(|left, right| left.key.cmp(&right.key));
    entries
}

fn compose_service_config(document: &Value, service: &str) -> ComposeServiceConfig {
    let service = document
        .get("services")
        .and_then(|services| services.get(service))
        .unwrap_or(&Value::Null);
    ComposeServiceConfig {
        image: service
            .get("image")
            .and_then(Value::as_str)
            .map(String::from),
        environment: environment_entries(service),
        volumes: list_values(service, "volumes"),
        ports: list_values(service, "ports"),
        depends_on: list_values(service, "depends_on"),
        memory_limit_mb: limit(service, "mem_limit", "memory").and_then(|v| memory_mb(&v)),
        cpu_limit: limit(service, "cpus", "cpus").and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }),
    }
}

/// A service's limit, from the short key or from `deploy.resources.limits.<long>`.
fn limit(service: &Value, short: &str, long: &str) -> Option<Value> {
    service
        .get(short)
        .or_else(|| service.pointer(&format!("/deploy/resources/limits/{long}")))
        .cloned()
}

/// Compose memory values: bytes as a number, or a string such as `512m` or `1.5g`.
fn memory_mb(value: &Value) -> Option<i64> {
    let bytes = match value {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let s = s.trim().to_ascii_lowercase();
            let s = s.strip_suffix('b').unwrap_or(&s);
            let (number, unit) = match s.char_indices().last()? {
                (i, c) if c.is_ascii_alphabetic() => (&s[..i], c),
                _ => (s, ' '),
            };
            let scale = match unit {
                ' ' => 1.0,
                'k' => 1024.0,
                'm' => 1024.0 * 1024.0,
                'g' => 1024.0 * 1024.0 * 1024.0,
                't' => 1024.0 * 1024.0 * 1024.0 * 1024.0,
                _ => return None,
            };
            number.trim().parse::<f64>().ok()? * scale
        }
        _ => return None,
    };
    Some((bytes / (1024.0 * 1024.0)).round() as i64)
}

#[derive(Deserialize)]
struct ServiceEnvironmentInput {
    key: String,
    value: String,
}

#[derive(Deserialize)]
struct ServiceUpdate {
    #[serde(default)]
    environment: Option<Vec<ServiceEnvironmentInput>>,
    #[serde(default)]
    ports: Option<Vec<String>>,
    #[serde(default)]
    volumes: Option<Vec<String>>,
    /// `null` removes the limit.
    #[serde(default, deserialize_with = "present")]
    memory_limit_mb: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    cpu_limit: Option<Option<f64>>,
}

#[derive(Serialize)]
struct ServiceUpdateResponse {
    #[serde(flatten)]
    service: ComposeServiceView,
    redeploy_required: bool,
}

fn compose_with_service_settings(
    yaml: &str,
    service: &str,
    update: &ServiceUpdate,
) -> AppResult<String> {
    let environment = update.environment.as_deref();
    let (ports, volumes) = (update.ports.as_deref(), update.volumes.as_deref());
    let mut document = validate::compose::parse(yaml)?;
    let services = document
        .get_mut("services")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| AppError::validation("compose: services must be a mapping"))?;
    let service_doc = services
        .get_mut(service)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            AppError::validation(format!("compose service `{service}` is not a mapping"))
        })?;

    if let Some(environment) = environment {
        let mut seen = HashSet::new();
        let mut values = serde_json::Map::new();
        for entry in environment {
            let key = entry.key.trim();
            validate::env_key(key)?;
            validate::env_value(key, &entry.value)?;
            if !seen.insert(key.to_string()) {
                return Err(AppError::validation(format!(
                    "duplicate environment key {key}"
                )));
            }
            values.insert(key.to_string(), Value::String(entry.value.clone()));
        }
        if values.is_empty() {
            service_doc.remove("environment");
        } else {
            service_doc.insert("environment".into(), Value::Object(values));
        }
    }

    for (key, values) in [("ports", ports), ("volumes", volumes)] {
        let Some(values) = values else {
            continue;
        };
        let mut seen = HashSet::new();
        let mut entries = Vec::with_capacity(values.len());
        for value in values {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            if value.contains('\0') {
                return Err(AppError::validation(format!(
                    "compose service {key} entries cannot contain null bytes"
                )));
            }
            if !seen.insert(value) {
                return Err(AppError::validation(format!(
                    "duplicate {key} entry {value}"
                )));
            }
            entries.push(Value::String(value.to_string()));
        }
        if entries.is_empty() {
            service_doc.remove(key);
        } else {
            service_doc.insert(key.into(), Value::Array(entries));
        }
    }

    // Limits are written as `mem_limit`/`cpus`; a `deploy.resources.limits` entry for the
    // same resource is dropped so the two cannot disagree.
    if let Some(memory) = update.memory_limit_mb {
        drop_deploy_limit(service_doc, "memory");
        match memory {
            Some(mb) => {
                validate::memory_limit_mb(mb)?;
                service_doc.insert("mem_limit".into(), Value::String(format!("{mb}m")));
            }
            None => {
                service_doc.remove("mem_limit");
            }
        }
    }
    if let Some(cpus) = update.cpu_limit {
        drop_deploy_limit(service_doc, "cpus");
        match cpus {
            Some(cores) => {
                validate::cpu_limit(cores)?;
                service_doc.insert("cpus".into(), serde_json::json!(cores));
            }
            None => {
                service_doc.remove("cpus");
            }
        }
    }

    let updated = serde_yaml_ng::to_string(&document)
        .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))?;
    validate::compose::check_raw(&updated)?;
    Ok(updated)
}

fn drop_deploy_limit(service: &mut serde_json::Map<String, Value>, key: &str) {
    if let Some(limits) = service
        .get_mut("deploy")
        .and_then(|d| d.get_mut("resources"))
        .and_then(|r| r.get_mut("limits"))
        .and_then(Value::as_object_mut)
    {
        limits.remove(key);
    }
}

async fn managed_compose_containers(
    state: &AppState,
    app: &App,
) -> AppResult<HashMap<String, ContainerHealth>> {
    Ok(state
        .registry
        .get(&app.node_id)?
        .list_managed_containers()
        .await?
        .into_iter()
        .filter(|container| container.app_id == app.id)
        .map(|container| (container.name.clone(), container))
        .collect())
}

fn compose_service_view(
    app: &App,
    service: String,
    config: ComposeServiceConfig,
    container: Option<&ContainerHealth>,
) -> ComposeServiceView {
    let container_name = compose_container_name(&app.resource_name, &service);
    ComposeServiceView {
        exposed: app.compose_service.as_deref() == Some(service.as_str()),
        name: service,
        container_name,
        image: config.image,
        environment: config.environment,
        volumes: config.volumes,
        ports: config.ports,
        depends_on: config.depends_on,
        memory_limit_mb: config.memory_limit_mb,
        cpu_limit: config.cpu_limit,
        present: container.is_some(),
        running: container.is_some_and(|c| c.running),
        restarting: container.is_some_and(|c| c.restarting),
        restart_count: container.map_or(0, |c| c.restart_count),
        health: container.and_then(|c| c.health.clone()),
    }
}

/// Runtime state for every service declared in the app's Compose file.
async fn list_services(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<ComposeServiceView>>> {
    let app = fetch_app(&state, &id).await?;
    let compose = compose_document(&state, &app).await?;
    let containers = managed_compose_containers(&state, &app).await?;
    Ok(Json(
        compose
            .services
            .into_iter()
            .map(|service| {
                let name = compose_container_name(&app.resource_name, &service);
                let config = compose_service_config(&compose.document, &service);
                compose_service_view(&app, service, config, containers.get(&name))
            })
            .collect(),
    ))
}

async fn update_service(
    _: AuthUser,
    State(state): State<AppState>,
    Path((id, service)): Path<(String, String)>,
    Json(req): Json<ServiceUpdate>,
) -> AppResult<Json<ServiceUpdateResponse>> {
    let lock = state.deploy_locks.get(&id);
    let _guard = lock.lock().await;
    let app = fetch_app(&state, &id).await?;
    let compose = compose_document(&state, &app).await?;
    check_compose_service(Some(&service), &compose.services)?;
    if req.environment.is_none()
        && req.ports.is_none()
        && req.volumes.is_none()
        && req.memory_limit_mb.is_none()
        && req.cpu_limit.is_none()
    {
        return Err(AppError::validation(
            "at least one service setting is required",
        ));
    }
    let updated_yaml = compose_with_service_settings(&compose.yaml, &service, &req)?;
    sqlx::query("UPDATE apps SET compose_yaml = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?")
        .bind(&updated_yaml)
        .bind(&id)
        .execute(&state.db)
        .await?;

    let document = validate::compose::parse(&updated_yaml)?;
    let containers = managed_compose_containers(&state, &app).await?;
    let container_name = compose_container_name(&app.resource_name, &service);
    let config = compose_service_config(&document, &service);
    Ok(Json(ServiceUpdateResponse {
        service: compose_service_view(&app, service, config, containers.get(&container_name)),
        redeploy_required: app.active_deployment_id.is_some(),
    }))
}

async fn service_control(
    _: AuthUser,
    State(state): State<AppState>,
    Path((id, service, action)): Path<(String, String, String)>,
) -> AppResult<Json<ComposeServiceView>> {
    let action = match action.as_str() {
        "start" => ContainerAction::Start,
        "restart" => ContainerAction::Restart,
        _ => return Err(AppError::NotFound),
    };
    let lock = state.container_locks.get(&id);
    let _guard = lock.lock().await;
    let app = fetch_app(&state, &id).await?;
    let compose = compose_document(&state, &app).await?;
    check_compose_service(Some(&service), &compose.services)?;
    if app.active_deployment_id.is_none() {
        return Err(AppError::Conflict("app has no deployed stack".into()));
    }
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM deployments WHERE app_id = ? AND status IN ('queued', 'building')",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await?;
    if pending > 0 {
        return Err(AppError::Conflict(
            "a deployment is in progress; wait for it to finish".into(),
        ));
    }
    let expected_name = compose_container_name(&app.resource_name, &service);
    let containers = managed_compose_containers(&state, &app).await?;
    let container = containers.get(&expected_name).ok_or_else(|| {
        AppError::Conflict(format!(
            "compose service `{service}` has no deployed container"
        ))
    })?;
    state
        .registry
        .get(&app.node_id)?
        .set_container_state(&container.id, action)
        .await?;
    let refreshed = managed_compose_containers(&state, &app).await?;
    let config = compose_service_config(&compose.document, &service);
    Ok(Json(compose_service_view(
        &app,
        service,
        config,
        refreshed.get(&expected_name),
    )))
}

/// WebSocket: live stdout/stderr for one service in a Compose stack.
async fn service_logs(
    _: AuthUser,
    State(state): State<AppState>,
    Path((id, service)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    ws: axum::extract::WebSocketUpgrade,
) -> AppResult<axum::response::Response> {
    super::ws::check_origin(&headers)?;
    let app = fetch_app(&state, &id).await?;
    let compose = compose_document(&state, &app).await?;
    check_compose_service(Some(&service), &compose.services)?;
    let expected_name = compose_container_name(&app.resource_name, &service);
    let containers = managed_compose_containers(&state, &app).await?;
    let container = containers.get(&expected_name).ok_or_else(|| {
        AppError::Conflict(format!(
            "compose service `{service}` has no deployed container"
        ))
    })?;
    let lines = state
        .registry
        .get(&app.node_id)?
        .stream_logs(&container.id)
        .await?;
    Ok(ws.on_upgrade(move |socket| super::ws::forward_lines(socket, lines)))
}

#[derive(Serialize)]
struct ComposeFile {
    compose_yaml: String,
}

/// The stored compose file of a compose app (as written, before interpolation).
async fn compose_file(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ComposeFile>> {
    let yaml: Option<String> = sqlx::query_scalar("SELECT compose_yaml FROM apps WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let compose_yaml = yaml.ok_or_else(|| AppError::validation("not a compose app"))?;
    Ok(Json(ComposeFile { compose_yaml }))
}

/// Current CPU and memory usage of the app's running containers (every service of a
/// compose app). Empty when nothing is running.
async fn stats(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<crate::executor::ContainerStats>>> {
    let app = fetch_app(&state, &id).await?;
    let ids: Vec<String> = if app.deploy_type == "compose" {
        managed_compose_containers(&state, &app)
            .await?
            .into_values()
            .filter(|c| c.running)
            .map(|c| c.id)
            .collect()
    } else {
        app.active_container_id.clone().into_iter().collect()
    };
    if ids.is_empty() {
        return Ok(Json(vec![]));
    }
    let mut stats = state
        .registry
        .get(&app.node_id)?
        .container_stats(&ids)
        .await?;
    stats.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(stats))
}

/// TLS certificate state of each of the app's domains, as served by its node's proxy.
async fn certificates(
    _: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<Vec<crate::executor::CertStatus>>> {
    let app = fetch_app(&state, &id).await?;
    let custom: Vec<String> =
        sqlx::query_scalar("SELECT hostname FROM domains WHERE app_id = ? ORDER BY hostname")
            .bind(&id)
            .fetch_all(&state.db)
            .await?;
    let hostnames = PublicNames::load(&state.db)
        .await?
        .hostnames(&app.name, app.exposed, &custom);
    if hostnames.is_empty() {
        return Ok(Json(vec![]));
    }
    Ok(Json(
        state
            .registry
            .get(&app.node_id)?
            .probe_certificates(&hostnames)
            .await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_compose_memory_values() {
        for (value, mb) in [
            (json!("512m"), Some(512)),
            (json!("1g"), Some(1024)),
            (json!("1.5G"), Some(1536)),
            (json!("256mb"), Some(256)),
            (json!(1_073_741_824), Some(1024)),
            (json!("lots"), None),
        ] {
            assert_eq!(memory_mb(&value), mb, "{value}");
        }
        let service = json!({"deploy": {"resources": {"limits": {"memory": "2g", "cpus": "0.5"}}}});
        assert_eq!(limit(&service, "mem_limit", "memory"), Some(json!("2g")));
        assert_eq!(limit(&service, "cpus", "cpus"), Some(json!("0.5")));
    }
}
