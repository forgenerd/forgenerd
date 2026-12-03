//! Git clone + image build, via the host `git`, `docker` (BuildKit) and `railpack` CLIs.
//! Arguments are always passed as separate argv entries, never through a shell, and
//! credentials only travel through environment variables (argv is visible in `ps`).

use std::collections::BTreeMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::process::Command;
use tokio::sync::mpsc;

use super::{RegistryConfig, run_logged};
use crate::executor::{BuildMethod, RegistryAuth};

const CLONE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct BuildRequest<'a> {
    pub app_id: &'a str,
    pub resource_name: &'a str,
    pub deployment_id: &'a str,
    pub repo_url: &'a str,
    pub branch: &'a str,
    /// Access token (https URLs) or private deploy key (ssh URLs).
    pub credential: Option<&'a str>,
    pub method: BuildMethod,
    /// Directory inside the repository to build from (validated relative path).
    pub build_dir: Option<&'a str>,
    /// Variables passed to the build. Values travel only through the build tool's
    /// environment, never argv; names are checked against the tools' own variables.
    pub build_env: &'a BTreeMap<String, String>,
    /// Registry logins for private base images.
    pub registries: &'a [RegistryAuth],
}

pub struct BuildOutput {
    pub image_ref: String,
    pub commit_sha: String,
}

/// Image tag for a built deployment: `forgenerd/<resource_name>:<deployment_id>`.
pub fn image_tag(resource_name: &str, deployment_id: &str) -> String {
    format!("forgenerd/{resource_name}:{deployment_id}")
}

pub async fn build(
    builds_dir: &Path,
    req: &BuildRequest<'_>,
    log: &mpsc::Sender<String>,
) -> Result<BuildOutput> {
    tokio::fs::create_dir_all(builds_dir).await?;
    let workdir = builds_dir.join(req.app_id);
    let key_file = builds_dir.join(format!("{}.key", req.app_id));
    // Fresh shallow clone every time; the directory is removed afterwards to save disk.
    let _ = tokio::fs::remove_dir_all(&workdir).await;
    let result = clone_and_build(builds_dir, &workdir, &key_file, req, log).await;
    let _ = tokio::fs::remove_dir_all(&workdir).await;
    let _ = tokio::fs::remove_file(&key_file).await;
    result
}

async fn clone_and_build(
    builds_dir: &Path,
    workdir: &Path,
    key_file: &Path,
    req: &BuildRequest<'_>,
    log: &mpsc::Sender<String>,
) -> Result<BuildOutput> {
    let repo_url = clone_url(req.repo_url, req.credential);
    let _ = log
        .send(format!("cloning {} (branch {})", repo_url, req.branch))
        .await;
    let shallow = clone_command(builds_dir, workdir, key_file, req, &repo_url, true)?;
    if let Err(err) = run_logged(shallow, log, CLONE_TIMEOUT).await {
        // Servers on git's "dumb" HTTP protocol cannot serve shallow clones.
        let _ = log
            .send(format!(
                "shallow clone failed ({err:#}); retrying with a full clone"
            ))
            .await;
        let _ = tokio::fs::remove_dir_all(workdir).await;
        let full = clone_command(builds_dir, workdir, key_file, req, &repo_url, false)?;
        run_logged(full, log, CLONE_TIMEOUT)
            .await
            .context("git clone failed")?;
    }

    let commit_sha = rev_parse_head(workdir).await?;
    let _ = log.send(format!("building commit {commit_sha}")).await;

    let context = build_context(workdir, req.build_dir).await?;
    let place = match req.build_dir {
        Some(dir) => format!("in {dir}"),
        None => "at the repository root".into(),
    };
    if req.build_dir.is_some() {
        let _ = log.send(format!("building {place}")).await;
    }

    if !req.build_env.is_empty() {
        let names: Vec<&str> = req.build_env.keys().map(String::as_str).collect();
        let _ = log
            .send(format!("build variables: {}", names.join(", ")))
            .await;
    }

    let tag = image_tag(req.resource_name, req.deployment_id);
    let registry_config = RegistryConfig::write(builds_dir, req.registries)?;
    match req.method {
        BuildMethod::Dockerfile => {
            if !context.join("Dockerfile").exists() {
                bail!(
                    "no Dockerfile {place}; set build_method to \"railpack\" for zero-config builds"
                );
            }
            let mut docker = Command::new("docker");
            docker
                .args(["build", "--progress=plain"])
                .arg("--label")
                .arg(format!("forgenerd.app_id={}", req.app_id));
            // `--build-arg NAME` without a value reads it from docker's environment.
            pass_build_env(&mut docker, "--build-arg", req.build_env);
            docker
                .args(["-t", &tag, "--"])
                .arg(&context)
                .env("DOCKER_BUILDKIT", "1");
            if let Some(config) = &registry_config {
                config.apply(&mut docker);
            }
            run_logged(docker, log, BUILD_TIMEOUT)
                .await
                .context("docker build failed")?;
        }
        BuildMethod::Railpack => {
            let mut railpack = Command::new("railpack");
            railpack.arg("build").arg(&context).args(["--name", &tag]);
            // `--env NAME` without a value reads it from railpack's environment; railpack
            // passes it to BuildKit as a build secret, so it is not stored in the image.
            pass_build_env(&mut railpack, "--env", req.build_env);
            if let Some(config) = &registry_config {
                config.apply(&mut railpack);
            }
            run_logged(railpack, log, BUILD_TIMEOUT).await.map_err(|err| {
                if is_missing_binary(&err) {
                    anyhow!("railpack is not installed on this node (it also needs a BuildKit daemon via BUILDKIT_HOST)")
                } else {
                    err.context("railpack build failed")
                }
            })?;
        }
    }
    Ok(BuildOutput {
        image_ref: tag,
        commit_sha,
    })
}

/// Name each variable after `flag` and set its value in the tool's environment only:
/// argv is visible to every user on the host (`ps`).
fn pass_build_env(cmd: &mut Command, flag: &str, env: &BTreeMap<String, String>) {
    for (name, value) in env {
        cmd.arg(flag).arg(name).env(name, value);
    }
}

/// The directory to build from. Resolved through symlinks, it must be a directory inside
/// the checkout: a repository could otherwise point the build at host files.
async fn build_context(workdir: &Path, build_dir: Option<&str>) -> Result<PathBuf> {
    let Some(dir) = build_dir else {
        return Ok(workdir.to_path_buf());
    };
    let root = tokio::fs::canonicalize(workdir).await?;
    let context = tokio::fs::canonicalize(workdir.join(dir))
        .await
        .map_err(|_| anyhow!("build directory {dir} does not exist in the repository"))?;
    if !context.starts_with(&root) {
        bail!("build directory {dir} resolves outside the repository");
    }
    if !tokio::fs::metadata(&context).await?.is_dir() {
        bail!("build directory {dir} is not a directory");
    }
    Ok(context)
}

fn clone_command(
    builds_dir: &Path,
    workdir: &Path,
    key_file: &Path,
    req: &BuildRequest<'_>,
    repo_url: &str,
    shallow: bool,
) -> Result<Command> {
    let mut git = Command::new("git");
    git.args([
        "-c",
        "protocol.file.allow=never",
        "-c",
        "protocol.ext.allow=never",
        "clone",
    ]);
    if shallow {
        git.args(["--depth", "1"]);
    }
    git.args([
        "--single-branch",
        "--no-tags",
        "--branch",
        req.branch,
        "--",
        repo_url,
    ])
    .arg(workdir)
    .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(credential) = req.credential {
        configure_credential(&mut git, builds_dir, key_file, repo_url, credential)?;
    }
    Ok(git)
}

/// Deploy keys only authenticate over SSH, so an `https://host/path` URL paired with
/// a private key is cloned as `ssh://git@host/path` (the form GitHub, GitLab and
/// Bitbucket all accept). Any other combination is used as given.
fn clone_url(repo_url: &str, credential: Option<&str>) -> String {
    if !credential.is_some_and(is_ssh_key) {
        return repo_url.to_string();
    }
    let Some(rest) = repo_url.strip_prefix("https://") else {
        return repo_url.to_string();
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    format!("ssh://git@{host}/{path}")
}

/// A git credential is either an SSH deploy key or an access token.
pub fn is_ssh_key(credential: &str) -> bool {
    let c = credential.trim_start();
    c.starts_with("-----BEGIN") && c.contains("PRIVATE KEY-----")
}

/// HTTPS: send the token as a Basic auth header via `GIT_CONFIG_*` env vars.
/// SSH: write the deploy key to a 0600 file and point `GIT_SSH_COMMAND` at it.
fn configure_credential(
    git: &mut Command,
    builds_dir: &Path,
    key_file: &Path,
    repo_url: &str,
    credential: &str,
) -> Result<()> {
    if repo_url.starts_with("https://") {
        let basic = STANDARD.encode(format!("x-access-token:{credential}"));
        git.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {basic}"),
            );
        return Ok(());
    }
    let mut key = credential.trim().to_string();
    key.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(key_file)
        .with_context(|| format!("writing deploy key {}", key_file.display()))?;
    std::io::Write::write_all(&mut file, key.as_bytes())?;
    let known_hosts = builds_dir.join("known_hosts");
    git.env(
        "GIT_SSH_COMMAND",
        format!(
            "ssh -i {} -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={}",
            shell_quote(key_file)?,
            shell_quote(&known_hosts)?
        ),
    );
    Ok(())
}

/// Single-quote a path for `GIT_SSH_COMMAND` (which git runs through a shell).
fn shell_quote(path: &Path) -> Result<String> {
    let s = path.to_str().ok_or_else(|| anyhow!("non-UTF-8 path"))?;
    if s.contains('\'') {
        bail!("path contains a quote: {s}");
    }
    Ok(format!("'{s}'"))
}

async fn rev_parse_head(workdir: &Path) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .context("git rev-parse")?;
    if !output.status.success() {
        bail!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn is_missing_binary(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Directory where builds happen: `<data_dir>/builds`.
pub fn builds_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("builds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_variable_values_stay_out_of_argv() {
        let env = BTreeMap::from([
            ("API_URL".to_string(), "https://api.example.com".to_string()),
            ("TOKEN".to_string(), "s3cret".to_string()),
        ]);
        let mut cmd = Command::new("docker");
        pass_build_env(&mut cmd, "--build-arg", &env);
        let cmd = cmd.as_std();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, ["--build-arg", "API_URL", "--build-arg", "TOKEN"]);
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|v| v.to_str())))
            .collect();
        assert_eq!(
            envs,
            [
                ("API_URL", Some("https://api.example.com")),
                ("TOKEN", Some("s3cret"))
            ]
        );
    }

    #[tokio::test]
    async fn build_context_stays_inside_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("apps/api")).unwrap();
        std::fs::write(repo.join("README"), "x").unwrap();
        std::fs::create_dir(tmp.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside"), repo.join("escape")).unwrap();
        std::os::unix::fs::symlink("/etc", repo.join("etc")).unwrap();

        assert_eq!(build_context(&repo, None).await.unwrap(), repo);
        let api = build_context(&repo, Some("apps/api")).await.unwrap();
        assert!(api.ends_with("repo/apps/api"), "{api:?}");
        for (dir, why) in [
            ("escape", "resolves outside"),
            ("etc", "resolves outside"),
            ("missing", "does not exist"),
            ("README", "not a directory"),
        ] {
            let err = build_context(&repo, Some(dir)).await.unwrap_err();
            assert!(err.to_string().contains(why), "{dir}: {err}");
        }
    }

    #[test]
    fn deploy_key_switches_https_to_ssh() {
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----";
        assert_eq!(
            clone_url("https://github.com/acme/app.git", Some(key)),
            "ssh://git@github.com/acme/app.git"
        );
        assert_eq!(
            clone_url("https://user@git.example.com:8443/g/app.git", Some(key)),
            "ssh://git@git.example.com/g/app.git"
        );
        assert_eq!(
            clone_url("git@github.com:acme/app.git", Some(key)),
            "git@github.com:acme/app.git"
        );
        assert_eq!(
            clone_url("https://github.com/acme/app.git", Some("ghp_token")),
            "https://github.com/acme/app.git"
        );
        assert_eq!(
            clone_url("https://github.com/acme/app.git", None),
            "https://github.com/acme/app.git"
        );
    }

    #[test]
    fn quoting_rejects_quotes() {
        assert_eq!(
            shell_quote(Path::new("/var/lib/x.key")).unwrap(),
            "'/var/lib/x.key'"
        );
        assert!(shell_quote(Path::new("/tmp/it's")).is_err());
    }
}
