//! Preview environments: one git app per open pull request, created from its parent's
//! settings and preview variables, and deleted when the pull request closes.
//!
//! The close event can be missed (the panel was down, or the delete failed), so an
//! hourly [`sweep`] also asks the git host about each preview's pull request, and deletes
//! previews of pull requests that closed. When the host can't say (no API token for a
//! private repository, or the host is unreachable), previews that haven't been deployed
//! for [`IDLE_DAYS`] are deleted instead.

use std::time::Duration;

use serde_json::Value;

use super::AppState;
use super::apps::{check_name_available, delete_app, fetch_app};
use super::env::{self, EnvTable};
use crate::auth::crypto::aad;
use crate::db::models::{App, Volume};
use crate::db::new_id;
use crate::error::AppResult;
use crate::validate;

async fn find(state: &AppState, parent_id: &str, pr: i64) -> AppResult<Option<App>> {
    Ok(sqlx::query_as::<_, App>(concat!(
        "SELECT ",
        crate::app_columns!(),
        " FROM apps WHERE preview_of = ? AND pr_number = ?"
    ))
    .bind(parent_id)
    .bind(pr)
    .fetch_optional(&state.db)
    .await?)
}

/// Held while a pull request's preview is created, updated or deleted, so a reopen can't
/// queue a deployment of a preview that a close is deleting.
pub(super) fn pr_lock(
    state: &AppState,
    parent_id: &str,
    pr: i64,
) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    state.deploy_locks.get(&format!("preview:{parent_id}:{pr}"))
}

pub(super) enum Ensured {
    Ready(Box<App>),
    /// The app already runs `max_previews` previews.
    Full,
    /// Previews are off and this pull request has none.
    Off,
}

/// The preview of pull request `pr`, updated to `head_branch`, or created when `create`.
/// The caller holds [`pr_lock`].
pub(super) async fn ensure(
    state: &AppState,
    parent: &App,
    pr: i64,
    head_branch: &str,
    host: GitHost,
    create: bool,
) -> AppResult<Ensured> {
    validate::git_branch(head_branch)?;
    if let Some(preview) = find(state, &parent.id, pr).await? {
        if preview.git_branch.as_deref() != Some(head_branch) {
            sqlx::query(
                "UPDATE apps SET git_branch = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ?",
            )
            .bind(head_branch)
            .bind(&preview.id)
            .execute(&state.db)
            .await?;
            return Ok(Ensured::Ready(Box::new(
                fetch_app(state, &preview.id).await?,
            )));
        }
        return Ok(Ensured::Ready(Box::new(preview)));
    }
    if !create {
        return Ok(Ensured::Off);
    }
    // One creation per app at a time: the count and the insert below must not interleave
    // with another pull request's, or a burst of them could pass the limit together.
    let lock = state.deploy_locks.get(&format!("previews:{}", parent.id));
    let _guard = lock.lock().await;
    // The limit as it is now, not as it was when the webhook loaded the app.
    let full: bool = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM apps WHERE preview_of = ?1) >= max_previews \
         FROM apps WHERE id = ?1",
    )
    .bind(&parent.id)
    .fetch_one(&state.db)
    .await?;
    if full {
        return Ok(Ensured::Full);
    }
    let id = create_preview(state, parent, pr, head_branch, host).await?;
    Ok(Ensured::Ready(Box::new(fetch_app(state, &id).await?)))
}

/// `<app>-pr-<n>`, shortened to fit a name's 63 characters. If another app holds that
/// name, a few characters of the new preview's id tell them apart.
async fn preview_name(state: &AppState, parent: &str, pr: i64, id: &str) -> AppResult<String> {
    let fit = |suffix: &str| {
        let room = 63usize.saturating_sub(suffix.len());
        let base: String = parent.chars().take(room).collect();
        format!("{}{suffix}", base.trim_end_matches('-'))
    };
    let name = fit(&format!("-pr-{pr}"));
    if check_name_available(state, &name, None).await.is_ok() {
        return Ok(name);
    }
    let tag: String = id
        .chars()
        .rev()
        .filter(char::is_ascii_alphanumeric)
        .take(4)
        .collect();
    let name = fit(&format!("-pr-{pr}-{tag}"));
    validate::app_name(&name)?;
    check_name_available(state, &name, None).await?;
    Ok(name)
}

async fn create_preview(
    state: &AppState,
    parent: &App,
    pr: i64,
    head_branch: &str,
    host: GitHost,
) -> AppResult<String> {
    let id = new_id();
    let name = preview_name(state, &parent.name, pr, &id).await?;
    let parent_credential: Option<String> =
        sqlx::query_scalar("SELECT git_credential_enc FROM apps WHERE id = ?")
            .bind(&parent.id)
            .fetch_one(&state.db)
            .await?;
    let credential = parent_credential
        .map(|enc| -> AppResult<String> {
            let plain = state
                .cipher
                .decrypt(&enc, &aad("apps", &parent.id, "git_credential_enc"))?;
            Ok(state
                .cipher
                .encrypt(&plain, &aad("apps", &id, "git_credential_enc"))?)
        })
        .transpose()?;
    let volumes = sqlx::query_as::<_, Volume>(
        "SELECT id, name, mount_path FROM volumes WHERE app_id = ? ORDER BY name",
    )
    .bind(&parent.id)
    .fetch_all(&state.db)
    .await?;
    let vars = env::decrypt_all(state, EnvTable::PreviewTemplate, &parent.id).await?;

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO apps (id, project_id, node_id, name, resource_name, deploy_type, \
         git_repo_url, git_branch, build_method, build_dir, git_credential_enc, container_port, \
         healthcheck_path, exposed, memory_limit_mb, cpu_limit, health_timeout_secs, \
         release_command, preview_of, pr_number, pr_host) \
         VALUES (?, ?, ?, ?, ?, 'git', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&parent.project_id)
    .bind(&parent.node_id)
    .bind(&name)
    .bind(&name)
    .bind(&parent.git_repo_url)
    .bind(head_branch)
    .bind(&parent.build_method)
    .bind(&parent.build_dir)
    .bind(credential)
    .bind(parent.container_port)
    .bind(&parent.healthcheck_path)
    .bind(parent.exposed)
    .bind(parent.memory_limit_mb)
    .bind(parent.cpu_limit)
    .bind(parent.health_timeout_secs)
    .bind(&parent.release_command)
    .bind(&parent.id)
    .bind(pr)
    .bind(host.as_str())
    .execute(&mut *tx)
    .await?;
    // Same mounts, new rows: Docker volume names derive from the preview's own
    // resource name, so a preview starts empty and never touches the app's data.
    for volume in &volumes {
        sqlx::query("INSERT INTO volumes (id, app_id, name, mount_path) VALUES (?, ?, ?, ?)")
            .bind(new_id())
            .bind(&id)
            .bind(&volume.name)
            .bind(&volume.mount_path)
            .execute(&mut *tx)
            .await?;
    }
    for var in &vars {
        env::write(&mut tx, state, EnvTable::App, &id, None, var).await?;
    }
    tx.commit().await?;
    tracing::info!(app_id = %parent.id, pr, preview = %name, "preview created");
    Ok(id)
}

/// Delete the preview of pull request `pr` with its volumes, if there is one.
/// Whether pull request `pr` has a preview.
pub(super) async fn exists(state: &AppState, parent_id: &str, pr: i64) -> AppResult<bool> {
    Ok(find(state, parent_id, pr).await?.is_some())
}

/// Delete the preview of pull request `pr` with its volumes, if there is one. Waits for
/// a running deployment of it, so callers that answer a request run it in the background.
pub(super) async fn remove(state: &AppState, parent_id: &str, pr: i64) -> AppResult<bool> {
    let lock = pr_lock(state, parent_id, pr);
    let _guard = lock.lock().await;
    remove_locked(state, parent_id, pr).await
}

/// [`remove`], for a caller that already holds [`pr_lock`].
pub(super) async fn remove_locked(state: &AppState, parent_id: &str, pr: i64) -> AppResult<bool> {
    match find(state, parent_id, pr).await? {
        Some(preview) => delete_app(state, &preview.id, true).await.map(|()| true),
        None => Ok(false),
    }
}

/// The kind of git host a pull request came from, which decides how its API is asked.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum GitHost {
    GitHub,
    /// Gitea and Forgejo.
    Gitea,
    GitLab,
}

impl GitHost {
    fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Gitea => "gitea",
            Self::GitLab => "gitlab",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        match value {
            "github" => Some(Self::GitHub),
            "gitea" => Some(Self::Gitea),
            "gitlab" => Some(Self::GitLab),
            _ => None,
        }
    }
}

/// Previews whose pull request can't be checked are deleted after this many days
/// without a deployment.
pub const IDLE_DAYS: i64 = 14;

#[derive(Debug, PartialEq)]
enum PrState {
    Open,
    Closed,
}

/// The API address of pull request `pr` of the repository at `repo_url`.
fn api_url(host: GitHost, repo_url: &str, pr: i64) -> Option<String> {
    // https keeps its port (a self-hosted HTTPS port); SSH forms name the SSH port, and
    // the API is on HTTPS's.
    let (authority, path) = if let Some(rest) = repo_url.strip_prefix("https://") {
        let (authority, path) = rest.split_once('/')?;
        (authority.rsplit('@').next()?.to_string(), path)
    } else if let Some(rest) = repo_url.strip_prefix("ssh://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        (host.split(':').next()?.to_string(), path)
    } else {
        let rest = repo_url.strip_prefix("git@")?;
        let (host, path) = rest.split_once(':')?;
        (host.to_string(), path)
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if authority.is_empty() || !path.contains('/') {
        return None;
    }
    Some(match host {
        GitHost::GitHub if authority == "github.com" => {
            format!("https://api.github.com/repos/{path}/pulls/{pr}")
        }
        // GitHub Enterprise Server.
        GitHost::GitHub => format!("https://{authority}/api/v3/repos/{path}/pulls/{pr}"),
        GitHost::Gitea => format!("https://{authority}/api/v1/repos/{path}/pulls/{pr}"),
        GitHost::GitLab => {
            let project: String = path
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        char::from(b).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect();
            format!("https://{authority}/api/v4/projects/{project}/merge_requests/{pr}")
        }
    })
}

fn parse_state(host: GitHost, body: &Value) -> Option<PrState> {
    match (host, body["state"].as_str()?) {
        (GitHost::GitHub | GitHost::Gitea, "open") | (GitHost::GitLab, "opened" | "locked") => {
            Some(PrState::Open)
        }
        (GitHost::GitHub | GitHost::Gitea, "closed") | (GitHost::GitLab, "closed" | "merged") => {
            Some(PrState::Closed)
        }
        _ => None,
    }
}

/// Whether the pull request is open, as its git host says; `None` when it can't be asked.
async fn pr_state(
    http: &reqwest::Client,
    host: GitHost,
    repo_url: &str,
    pr: i64,
    token: Option<&str>,
) -> Option<PrState> {
    let url = api_url(host, repo_url, pr)?;
    let mut request = http.get(&url).header("accept", "application/json");
    if let Some(token) = token {
        request = match host {
            GitHost::GitHub => request.bearer_auth(token),
            GitHost::Gitea => request.header("authorization", format!("token {token}")),
            GitHost::GitLab => request.header("private-token", token),
        };
    }
    let response = request.send().await.ok()?.error_for_status().ok()?;
    parse_state(host, &response.json::<Value>().await.ok()?)
}

#[derive(sqlx::FromRow)]
struct SweptPreview {
    id: String,
    name: String,
    preview_of: String,
    pr_number: i64,
    pr_host: Option<String>,
    git_repo_url: Option<String>,
    git_credential_enc: Option<String>,
    idle: bool,
}

/// Delete previews whose pull request closed, or that can't be checked and have been
/// idle for [`IDLE_DAYS`]. Returns how many were deleted; a run already in progress
/// makes this one return 0.
pub async fn sweep(state: &AppState) -> AppResult<usize> {
    let lock = state.deploy_locks.get("previews:sweep");
    let Ok(_guard) = lock.try_lock() else {
        return Ok(0);
    };
    let previews = sqlx::query_as::<_, SweptPreview>(
        "SELECT id, name, preview_of, pr_number, pr_host, git_repo_url, git_credential_enc, \
         julianday(COALESCE((SELECT MAX(started_at) FROM deployments WHERE app_id = apps.id), \
         created_at)) < julianday('now') - ? AS idle \
         FROM apps WHERE preview_of IS NOT NULL",
    )
    .bind(IDLE_DAYS)
    .fetch_all(&state.db)
    .await?;
    if previews.is_empty() {
        return Ok(0);
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        // A redirect must not carry the token to another host.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("forgenerd/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(anyhow::Error::from)?;
    let mut deleted = 0;
    for preview in previews {
        let token = match &preview.git_credential_enc {
            Some(enc) => Some(
                state
                    .cipher
                    .decrypt(enc, &aad("apps", &preview.id, "git_credential_enc"))?,
            ),
            None => None,
        };
        // Enabling previews requires a token over a deploy key, but a key set before that
        // rule existed can't call the API; without a token a public repository answers.
        let token = token.filter(|c| !crate::docker::builder::is_ssh_key(c));
        let asked = match (
            preview.pr_host.as_deref().and_then(GitHost::parse),
            &preview.git_repo_url,
        ) {
            (Some(host), Some(repo)) => {
                pr_state(&http, host, repo, preview.pr_number, token.as_deref()).await
            }
            _ => None,
        };
        let reason = match asked {
            Some(PrState::Closed) => "pull request closed",
            None if preview.idle => "pull request could not be checked, preview idle",
            _ => continue,
        };
        match remove(state, &preview.preview_of, preview.pr_number).await {
            Ok(removed) => {
                tracing::info!(preview = %preview.name, reason, "preview deleted");
                deleted += usize::from(removed);
            }
            Err(err) => {
                tracing::warn!(preview = %preview.name, error = %err, "preview deletion failed")
            }
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_each_hosts_api_address() {
        let cases = [
            (
                GitHost::GitHub,
                "https://github.com/acme/web.git",
                "https://api.github.com/repos/acme/web/pulls/7",
            ),
            (
                GitHost::GitHub,
                "git@github.com:acme/web.git",
                "https://api.github.com/repos/acme/web/pulls/7",
            ),
            (
                GitHost::GitHub,
                "https://ghe.example.com/acme/web",
                "https://ghe.example.com/api/v3/repos/acme/web/pulls/7",
            ),
            (
                GitHost::Gitea,
                "https://git.example.com:3000/acme/web.git",
                "https://git.example.com:3000/api/v1/repos/acme/web/pulls/7",
            ),
            (
                GitHost::Gitea,
                "ssh://git@git.example.com:2222/acme/web.git",
                "https://git.example.com/api/v1/repos/acme/web/pulls/7",
            ),
            (
                GitHost::GitLab,
                "https://gitlab.com/group/sub/web.git",
                "https://gitlab.com/api/v4/projects/group%2Fsub%2Fweb/merge_requests/7",
            ),
            (
                GitHost::GitLab,
                "https://oauth2:tok@gitlab.example.com/g/web",
                "https://gitlab.example.com/api/v4/projects/g%2Fweb/merge_requests/7",
            ),
        ];
        for (host, repo, expected) in cases {
            assert_eq!(api_url(host, repo, 7).as_deref(), Some(expected), "{repo}");
        }
        assert_eq!(api_url(GitHost::GitHub, "https://github.com/web", 7), None);
    }

    #[test]
    fn reads_pull_request_state() {
        let state = |host, s: &str| parse_state(host, &json!({ "state": s }));
        assert_eq!(state(GitHost::GitHub, "open"), Some(PrState::Open));
        assert_eq!(state(GitHost::GitHub, "closed"), Some(PrState::Closed));
        assert_eq!(state(GitHost::Gitea, "closed"), Some(PrState::Closed));
        assert_eq!(state(GitHost::GitLab, "opened"), Some(PrState::Open));
        assert_eq!(state(GitHost::GitLab, "locked"), Some(PrState::Open));
        assert_eq!(state(GitHost::GitLab, "merged"), Some(PrState::Closed));
        assert_eq!(state(GitHost::GitLab, "open"), None);
        assert_eq!(parse_state(GitHost::GitHub, &json!({})), None);
    }

    /// Asks real git hosts about long-closed public pull requests. Needs the network:
    /// `cargo test --lib -- --ignored real_hosts`.
    #[tokio::test]
    #[ignore = "calls public git host APIs"]
    async fn real_hosts_report_closed_pull_requests() {
        let http = reqwest::Client::builder()
            .user_agent(concat!("forgenerd/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        for (host, repo, pr) in [
            (
                GitHost::GitHub,
                "https://github.com/rust-lang/rust.git",
                120000,
            ),
            (
                GitHost::GitLab,
                "https://gitlab.com/gitlab-org/gitlab.git",
                1,
            ),
            (GitHost::Gitea, "https://gitea.com/gitea/docs.git", 668),
            (
                GitHost::Gitea,
                "https://codeberg.org/forgejo/forgejo.git",
                15498,
            ),
        ] {
            let state = pr_state(&http, host, repo, pr, None).await;
            println!("{repo} #{pr}: {state:?}");
            assert_eq!(state, Some(PrState::Closed), "{repo} #{pr}");
        }
    }
}
