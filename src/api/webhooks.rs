//! `POST /webhooks/git/{app_id}`: push and pull request webhooks from GitHub, Gitea/Forgejo
//! (HMAC-SHA256 of the body in `X-Hub-Signature-256` / `X-Gitea-Signature`) and GitLab
//! (shared token in `X-Gitlab-Token`). Pull requests drive preview environments.
//!
//! `POST /webhooks/deploy/{app_id}`: deploy hook for CI, with the secret as a bearer
//! token. It can only queue a deployment of that app, unlike an API token.
//!
//! Unauthenticated by session; the per-app secret is the credential.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use super::AppState;
use super::previews;
use crate::auth::crypto::aad;
use crate::deploy::pipeline::{self, Trigger};
use crate::error::{AppError, AppResult};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/git/{app_id}", post(git_push))
        .route("/deploy/{app_id}", post(deploy_hook))
}

/// Verify the request against the app's secret. Any failure is reported as 404 so the
/// endpoint does not reveal which app ids exist.
pub fn verify(headers: &HeaderMap, body: &[u8], secret: &str) -> bool {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(token) = header("x-gitlab-token") {
        return bool::from(token.as_bytes().ct_eq(secret.as_bytes()));
    }
    let signature = header("x-hub-signature-256")
        .map(|s| s.strip_prefix("sha256=").unwrap_or(s))
        .or_else(|| header("x-gitea-signature"));
    let Some(Ok(signature)) = signature.map(hex::decode) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&signature).is_ok()
}

/// Decrypted webhook secret of a deployable app; `NotFound` otherwise.
async fn app_secret(state: &AppState, app_id: &str) -> AppResult<(String, String)> {
    let row: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT webhook_secret_enc, deploy_type FROM apps WHERE id = ?")
            .bind(app_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((Some(secret_enc), deploy_type)) = row else {
        return Err(AppError::NotFound);
    };
    let secret = state
        .cipher
        .decrypt(&secret_enc, &aad("apps", app_id, "webhook_secret_enc"))?;
    Ok((secret, deploy_type))
}

/// `Authorization: Bearer <secret>`, compared in constant time.
pub fn verify_bearer(headers: &HeaderMap, secret: &str) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token)
        .is_some_and(|token| bool::from(token.trim().as_bytes().ct_eq(secret.as_bytes())))
}

async fn deploy_hook(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    headers: HeaderMap,
) -> AppResult<(StatusCode, Json<Value>)> {
    let (secret, deploy_type) = app_secret(&state, &app_id).await?;
    if deploy_type == "draft" || !verify_bearer(&headers, &secret) {
        tracing::warn!(app_id, "deploy hook rejected");
        return Err(AppError::NotFound);
    }
    let app = sqlx::query_as::<_, crate::db::models::App>(concat!(
        "SELECT ",
        crate::app_columns!(),
        " FROM apps WHERE id = ?"
    ))
    .bind(&app_id)
    .fetch_one(&state.db)
    .await?;
    let deployment_id = pipeline::enqueue(&state, &app, Trigger::Build).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "deployment_id": deployment_id })),
    ))
}

async fn git_push(
    State(state): State<AppState>,
    Path(app_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<(StatusCode, Json<Value>)> {
    let (secret, deploy_type) = app_secret(&state, &app_id).await?;
    if deploy_type != "git" {
        return Err(AppError::NotFound);
    }
    if !verify(&headers, &body, &secret) {
        tracing::warn!(app_id, "git webhook rejected: bad signature");
        return Err(AppError::NotFound);
    }

    let event = headers
        .get("x-github-event")
        .or_else(|| headers.get("x-gitea-event"))
        .or_else(|| headers.get("x-gitlab-event"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("push");
    if event == "ping" {
        return Ok((StatusCode::OK, Json(json!({ "ok": "pong" }))));
    }

    let payload: Value = serde_json::from_slice(&body).map_err(|_| {
        AppError::validation(
            "payload must be JSON (set the webhook content type to application/json)",
        )
    })?;
    let app = sqlx::query_as::<_, crate::db::models::App>(concat!(
        "SELECT ",
        crate::app_columns!(),
        " FROM apps WHERE id = ?"
    ))
    .bind(&app_id)
    .fetch_one(&state.db)
    .await?;
    if let Some(pr) = PrEvent::parse(event, &payload) {
        // Gitea and Forgejo also send `X-GitHub-Event`; their own header comes first.
        let host = if headers.contains_key("x-gitlab-event") {
            previews::GitHost::GitLab
        } else if headers.contains_key("x-gitea-event") || headers.contains_key("x-forgejo-event") {
            previews::GitHost::Gitea
        } else {
            previews::GitHost::GitHub
        };
        return pull_request(&state, app, pr, host).await;
    }
    let branch = app.git_branch.as_deref().unwrap_or("main");
    let pushed = payload["ref"].as_str().unwrap_or_default();
    if pushed != format!("refs/heads/{branch}") {
        return Ok((
            StatusCode::OK,
            Json(
                json!({ "ignored": format!("push to {pushed:?}, app tracks refs/heads/{branch}") }),
            ),
        ));
    }
    let deployment_id = pipeline::enqueue(&state, &app, Trigger::Build).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "deployment_id": deployment_id })),
    ))
}

#[derive(Debug, PartialEq)]
enum PrAction {
    Deploy,
    Close,
    Ignore,
}

/// A pull request (merge request on GitLab) event.
#[derive(Debug, PartialEq)]
struct PrEvent {
    number: i64,
    head_branch: String,
    /// Opened from a branch of the same repository, not a fork.
    same_repo: bool,
    action: PrAction,
}

impl PrEvent {
    /// `None` for events that are not about a pull request.
    fn parse(event: &str, payload: &Value) -> Option<Self> {
        match event {
            "pull_request" => {
                let pr = &payload["pull_request"];
                let repo = |side: &str| pr[side]["repo"]["full_name"].as_str();
                Some(Self {
                    number: payload["number"]
                        .as_i64()
                        .or_else(|| pr["number"].as_i64())?,
                    head_branch: pr["head"]["ref"].as_str()?.to_string(),
                    same_repo: repo("head").is_some() && repo("head") == repo("base"),
                    action: match payload["action"].as_str()? {
                        // Gitea and Forgejo say `synchronized`.
                        "opened" | "reopened" | "synchronize" | "synchronized" => PrAction::Deploy,
                        "closed" => PrAction::Close,
                        _ => PrAction::Ignore,
                    },
                })
            }
            "Merge Request Hook" => {
                let mr = &payload["object_attributes"];
                let project = |side: &str| mr[side].as_i64();
                Some(Self {
                    number: mr["iid"].as_i64()?,
                    head_branch: mr["source_branch"].as_str()?.to_string(),
                    same_repo: project("source_project_id").is_some()
                        && project("source_project_id") == project("target_project_id"),
                    action: match mr["action"].as_str()? {
                        "open" | "reopen" => PrAction::Deploy,
                        // Only new commits redeploy, not title or label edits.
                        "update" if mr["oldrev"].is_string() => PrAction::Deploy,
                        "close" | "merge" => PrAction::Close,
                        _ => PrAction::Ignore,
                    },
                })
            }
            _ => None,
        }
    }
}

fn ignored(reason: &str) -> AppResult<(StatusCode, Json<Value>)> {
    Ok((StatusCode::OK, Json(json!({ "ignored": reason }))))
}

async fn pull_request(
    state: &AppState,
    app: crate::db::models::App,
    pr: PrEvent,
    host: previews::GitHost,
) -> AppResult<(StatusCode, Json<Value>)> {
    if pr.action == PrAction::Close {
        // Runs even with previews off, so no preview outlives its pull request, and even
        // when none exists yet, in case one is still being created.
        let existed = previews::exists(state, &app.id, pr.number).await?;
        // Take the lock before answering, so a reopen right after this can't update the
        // preview before it is deleted; a removal already running is waited for below.
        let lock = previews::pr_lock(state, &app.id, pr.number);
        let held = lock.clone().try_lock_owned().ok();
        let state = state.clone();
        tokio::spawn(async move {
            let _guard = match held {
                Some(guard) => guard,
                None => lock.lock_owned().await,
            };
            if let Err(err) = previews::remove_locked(&state, &app.id, pr.number).await {
                tracing::error!(app_id = %app.id, pr = pr.number, error = %err, "preview removal failed");
            }
        });
        return if existed {
            Ok((StatusCode::ACCEPTED, Json(json!({ "removing": pr.number }))))
        } else {
            ignored("this pull request has no preview")
        };
    }
    if !pr.same_repo {
        return ignored("pull requests from forks get no preview");
    }
    if pr.action == PrAction::Ignore {
        return ignored("pull request event does not change the code");
    }
    let lock = previews::pr_lock(state, &app.id, pr.number);
    let Ok(guard) = lock.clone().try_lock_owned() else {
        // The preview is being deleted (closed, then reopened) or updated by another
        // delivery. Deleting can wait on a build, so wait in the background and deploy
        // afterwards: git hosts give up on slow webhooks.
        let state = state.clone();
        let number = pr.number;
        tokio::spawn(async move {
            let _guard = lock.lock_owned().await;
            if let Err(err) = deploy_preview(&state, &app, &pr, host).await {
                tracing::error!(app_id = %app.id, pr = number, error = %err, "preview deployment failed");
            }
        });
        return Ok((StatusCode::ACCEPTED, Json(json!({ "pending": number }))));
    };
    let response = deploy_preview(state, &app, &pr, host).await;
    drop(guard);
    response
}

/// Create or update the preview and queue a deployment of it. The caller holds the pull
/// request's lock.
async fn deploy_preview(
    state: &AppState,
    app: &crate::db::models::App,
    pr: &PrEvent,
    host: previews::GitHost,
) -> AppResult<(StatusCode, Json<Value>)> {
    // With previews off, existing previews keep following their pull requests until they
    // close; only new ones are not made.
    let preview = match previews::ensure(
        state,
        app,
        pr.number,
        &pr.head_branch,
        host,
        app.previews_enabled,
    )
    .await?
    {
        previews::Ensured::Ready(preview) => *preview,
        previews::Ensured::Full => {
            tracing::info!(app_id = %app.id, pr = pr.number, "preview limit reached");
            return ignored("preview limit reached");
        }
        previews::Ensured::Off => return ignored("previews are off for this app"),
    };
    let deployment_id = pipeline::enqueue(state, &preview, Trigger::Build).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "preview_id": preview.id, "deployment_id": deployment_id })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn verifies_each_provider_style() {
        let body = br#"{"ref":"refs/heads/main"}"#;
        let mut gh = HeaderMap::new();
        gh.insert(
            "x-hub-signature-256",
            HeaderValue::from_str(&format!("sha256={}", sign("s3", body))).unwrap(),
        );
        assert!(verify(&gh, body, "s3"));
        assert!(!verify(&gh, body, "other"));
        assert!(!verify(&gh, b"tampered", "s3"));

        let mut gitea = HeaderMap::new();
        gitea.insert(
            "x-gitea-signature",
            HeaderValue::from_str(&sign("s3", body)).unwrap(),
        );
        assert!(verify(&gitea, body, "s3"));

        let mut gitlab = HeaderMap::new();
        gitlab.insert("x-gitlab-token", HeaderValue::from_static("s3"));
        assert!(verify(&gitlab, body, "s3"));
        gitlab.insert("x-gitlab-token", HeaderValue::from_static("nope"));
        assert!(!verify(&gitlab, body, "s3"));

        assert!(!verify(&HeaderMap::new(), body, "s3"));
    }

    #[test]
    fn deploy_hooks_take_the_secret_as_a_bearer_token() {
        let with = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", HeaderValue::from_static(value));
            headers
        };
        assert!(verify_bearer(&with("Bearer s3"), "s3"));
        assert!(verify_bearer(&with("bearer s3"), "s3"));
        assert!(!verify_bearer(&with("Bearer s4"), "s3"));
        assert!(!verify_bearer(&with("Bearer s3x"), "s3"));
        assert!(!verify_bearer(&with("Basic s3"), "s3"));
        assert!(!verify_bearer(&with("s3"), "s3"));
        assert!(!verify_bearer(&HeaderMap::new(), "s3"));
    }

    #[test]
    fn parses_pull_request_events() {
        let github = |action: &str, head: &str| {
            json!({
                "action": action,
                "number": 7,
                "pull_request": {
                    "head": { "ref": "feature", "repo": { "full_name": head } },
                    "base": { "ref": "main", "repo": { "full_name": "me/app" } },
                },
            })
        };
        let pr = PrEvent::parse("pull_request", &github("opened", "me/app")).unwrap();
        assert_eq!(
            pr,
            PrEvent {
                number: 7,
                head_branch: "feature".into(),
                same_repo: true,
                action: PrAction::Deploy,
            }
        );
        for (action, expected) in [
            ("reopened", PrAction::Deploy),
            ("synchronize", PrAction::Deploy),
            ("synchronized", PrAction::Deploy),
            ("closed", PrAction::Close),
            ("labeled", PrAction::Ignore),
        ] {
            let pr = PrEvent::parse("pull_request", &github(action, "me/app")).unwrap();
            assert_eq!(pr.action, expected, "{action}");
        }
        let fork = PrEvent::parse("pull_request", &github("opened", "them/app")).unwrap();
        assert!(!fork.same_repo);
        assert!(PrEvent::parse("push", &github("opened", "me/app")).is_none());

        let gitlab = |action: &str, oldrev: Option<&str>, source: i64| {
            let mut attrs = json!({
                "iid": 3,
                "action": action,
                "source_branch": "fix",
                "source_project_id": source,
                "target_project_id": 1,
            });
            if let Some(rev) = oldrev {
                attrs["oldrev"] = json!(rev);
            }
            json!({ "object_kind": "merge_request", "object_attributes": attrs })
        };
        let mr = PrEvent::parse("Merge Request Hook", &gitlab("open", None, 1)).unwrap();
        assert_eq!((mr.number, mr.head_branch.as_str()), (3, "fix"));
        assert!(mr.same_repo);
        assert_eq!(mr.action, PrAction::Deploy);
        for (action, oldrev, expected) in [
            ("reopen", None, PrAction::Deploy),
            ("update", Some("abc"), PrAction::Deploy),
            ("update", None, PrAction::Ignore),
            ("close", None, PrAction::Close),
            ("merge", None, PrAction::Close),
            ("approved", None, PrAction::Ignore),
        ] {
            let mr = PrEvent::parse("Merge Request Hook", &gitlab(action, oldrev, 1)).unwrap();
            assert_eq!(mr.action, expected, "{action}");
        }
        let fork = PrEvent::parse("Merge Request Hook", &gitlab("open", None, 2)).unwrap();
        assert!(!fork.same_repo);
    }
}
