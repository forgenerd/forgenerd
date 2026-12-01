//! Thin wrapper around the local Docker Engine (bollard). Only `executor::local` uses it.

pub mod backup;
pub mod builder;
pub mod compose;
pub mod container;

use std::collections::HashMap;
use std::net::IpAddr;

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bollard::Docker;
use bollard::auth::DockerCredentials;
use bollard::errors::Error as DockerError;
use bollard::models::NetworkCreateRequest;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::executor::RegistryAuth;

pub const NETWORK: &str = "forgenerd-internal";

/// Log driver and rotation for every long-running container forgenerd creates. Docker's
/// default `json-file` driver never rotates, so a chatty app would slowly fill the disk.
/// Keeps `json-file` so `docker logs` and tools reading the files keep working.
const LOG_DRIVER: &str = "json-file";
const LOG_OPTIONS: [(&str, &str); 2] = [("max-size", "10m"), ("max-file", "3")];

pub fn log_config() -> bollard::models::HostConfigLogConfig {
    bollard::models::HostConfigLogConfig {
        typ: Some(LOG_DRIVER.into()),
        config: Some(
            LOG_OPTIONS
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ),
    }
}

/// The same policy as a Compose `logging` section.
pub fn compose_logging() -> Value {
    let options: Map<String, Value> = LOG_OPTIONS
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    json!({ "driver": LOG_DRIVER, "options": options })
}

pub fn connect() -> Result<Docker> {
    Docker::connect_with_local_defaults().context("connecting to the Docker socket")
}

pub fn is_not_found(err: &DockerError) -> bool {
    matches!(
        err,
        DockerError::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

/// Ensure the `forgenerd-internal` bridge network exists and return its gateway address
/// (the host's IP on that network).
pub async fn ensure_network(docker: &Docker) -> Result<IpAddr> {
    match docker.inspect_network(NETWORK, None).await {
        Ok(_) => {}
        Err(err) if is_not_found(&err) => {
            tracing::info!(network = NETWORK, "creating Docker network");
            docker
                .create_network(NetworkCreateRequest {
                    name: NETWORK.into(),
                    driver: Some("bridge".into()),
                    labels: Some(HashMap::from([("forgenerd.managed".into(), "true".into())])),
                    ..Default::default()
                })
                .await
                .with_context(|| format!("creating network {NETWORK}"))?;
        }
        Err(err) => return Err(err).with_context(|| format!("inspecting network {NETWORK}")),
    }

    let network = docker
        .inspect_network(NETWORK, None)
        .await
        .with_context(|| format!("inspecting network {NETWORK}"))?;
    network
        .ipam
        .and_then(|ipam| ipam.config)
        .into_iter()
        .flatten()
        .filter_map(|cfg| cfg.gateway)
        .find_map(|gw| gw.parse::<IpAddr>().ok().filter(IpAddr::is_ipv4))
        .ok_or_else(|| anyhow!("network {NETWORK} has no IPv4 gateway"))
}

/// Pull `image` (logging in with `auth` when given), forwarding progress lines to `log`.
pub async fn pull_image(
    docker: &Docker,
    image: &str,
    auth: Option<&RegistryAuth>,
    log: &mut impl FnMut(String),
) -> Result<()> {
    let (from_image, tag) = split_tag(image);
    let options = bollard::query_parameters::CreateImageOptionsBuilder::new()
        .from_image(from_image)
        .tag(tag)
        .build();
    let credentials = auth.map(|auth| DockerCredentials {
        username: Some(auth.username.clone()),
        password: Some(auth.password.clone()),
        serveraddress: Some(auth.server_address().to_string()),
        ..Default::default()
    });
    let mut stream = docker.create_image(Some(options), None, credentials);
    let mut last = String::new();
    while let Some(item) = stream.next().await {
        let info = item.with_context(|| format!("pulling {image}"))?;
        if let Some(err) = info.error_detail.and_then(|d| d.message) {
            return Err(anyhow!("pulling {image}: {err}"));
        }
        // Skip per-chunk progress bars; keep one line per layer state change.
        if info
            .progress_detail
            .as_ref()
            .is_some_and(|p| p.current.is_some())
        {
            continue;
        }
        let line = match (info.id, info.status) {
            (Some(id), Some(status)) => format!("{id}: {status}"),
            (None, Some(status)) => status,
            _ => continue,
        };
        if line != last {
            log(line.clone());
            last = line;
        }
    }
    Ok(())
}

/// Split `repo[:tag][@digest]` into the `fromImage` / `tag` pair the API expects.
fn split_tag(image: &str) -> (&str, &str) {
    if image.contains('@') {
        return (image, "");
    }
    let last_segment = image.rsplit('/').next().unwrap_or(image);
    match last_segment.rsplit_once(':') {
        Some((_, tag)) => (&image[..image.len() - tag.len() - 1], tag),
        None => (image, "latest"),
    }
}

/// A private Docker CLI config directory holding registry logins, for one `docker build`,
/// `railpack` or `docker compose` run. Removed on drop. Logins never go through
/// `docker login`, so nothing is left in the host's own config. That config's other
/// settings (proxies, plugin dirs, credential helpers for other registries) carry over.
pub(crate) struct RegistryConfig {
    dir: PathBuf,
}

impl RegistryConfig {
    /// `Ok(None)` when no logins are configured: the CLI keeps its usual config.
    pub fn write(parent: &Path, registries: &[RegistryAuth]) -> Result<Option<Self>> {
        if registries.is_empty() {
            return Ok(None);
        }
        let host_dir = std::env::var_os("DOCKER_CONFIG")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".docker")));
        let host_config = host_dir
            .as_ref()
            .and_then(|dir| std::fs::read(dir.join("config.json")).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let config = merge_logins(host_config, host_dir.as_deref(), registries);

        std::fs::create_dir_all(parent)?;
        let dir = parent.join(format!(".docker-{}", uuid::Uuid::now_v7().simple()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        let this = Self { dir };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(this.dir.join("config.json"))?;
        std::io::Write::write_all(&mut file, &serde_json::to_vec(&config)?)?;
        Ok(Some(this))
    }

    pub fn apply(&self, cmd: &mut Command) {
        cmd.env("DOCKER_CONFIG", &self.dir);
    }
}

impl Drop for RegistryConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The host's CLI config (if any) with forgenerd's logins added; they win over the
/// host's for the same registry.
fn merge_logins(
    host_config: Option<Value>,
    host_dir: Option<&Path>,
    registries: &[RegistryAuth],
) -> Value {
    let mut config = host_config
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let obj = config.as_object_mut().expect("object");
    // Contexts live in the host config dir; forgenerd always uses the default engine.
    obj.remove("currentContext");
    if let Some(dir) = host_dir {
        let dirs = obj
            .entry("cliPluginsExtraDirs")
            .or_insert_with(|| json!([]));
        if let Some(dirs) = dirs.as_array_mut() {
            dirs.push(json!(dir.join("cli-plugins")));
        }
    }
    let mut auths = Map::new();
    let mut helpers = Map::new();
    for auth in registries {
        let token = STANDARD.encode(format!("{}:{}", auth.username, auth.password));
        auths.insert(auth.server_address().into(), json!({ "auth": token }));
        // An empty helper makes the CLI read this registry from `auths` even when the
        // host config sets a `credsStore` or a helper for it.
        helpers.insert(auth.server_address().into(), json!(""));
        helpers.insert(auth.host.clone(), json!(""));
    }
    for (key, extra) in [("auths", auths), ("credHelpers", helpers)] {
        let entry = obj.entry(key).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        entry.as_object_mut().expect("object").extend(extra);
    }
    config
}

/// Environment for child processes that must not inherit forgenerd's own environment
/// (which may hold `FORGENERD_MASTER_KEY`): only what the Docker CLI needs.
pub(crate) fn minimal_env(cmd: &mut Command) {
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "DOCKER_HOST",
        "DOCKER_CONFIG",
        "DOCKER_CONTEXT",
        "DOCKER_CERT_PATH",
        "DOCKER_TLS_VERIFY",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
}

/// Run a command, forwarding stdout and stderr lines to `log`; fail on non-zero exit or
/// timeout (the child is killed when dropped).
pub(crate) async fn run_logged(
    mut cmd: Command,
    log: &mpsc::Sender<String>,
    timeout: Duration,
) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;

    let pump = async {
        let mut out = BufReader::new(stdout).lines();
        let mut err = BufReader::new(stderr).lines();
        let (mut out_done, mut err_done) = (false, false);
        while !(out_done && err_done) {
            tokio::select! {
                line = out.next_line(), if !out_done => match line? {
                    Some(l) => if !l.trim().is_empty() { let _ = log.send(l).await; },
                    None => out_done = true,
                },
                line = err.next_line(), if !err_done => match line? {
                    Some(l) => if !l.trim().is_empty() { let _ = log.send(l).await; },
                    None => err_done = true,
                },
            }
        }
        child.wait().await
    };
    let status = tokio::time::timeout(timeout, pump)
        .await
        .map_err(|_| anyhow!("timed out after {}s", timeout.as_secs()))??;
    if !status.success() {
        bail!("exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[tokio::test]
    async fn run_logged_captures_both_streams_and_exit_code() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let err = run_logged(cmd, &tx, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exit status: 3"), "{err}");
        drop(tx);
        let mut lines = Vec::new();
        while let Some(l) = rx.recv().await {
            lines.push(l);
        }
        lines.sort();
        assert_eq!(lines, vec!["err", "out"]);
    }

    #[tokio::test]
    async fn run_logged_times_out() {
        let (tx, _rx) = mpsc::channel(16);
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let err = run_logged(cmd, &tx, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    fn login(host: &str) -> RegistryAuth {
        RegistryAuth {
            host: host.into(),
            username: "bot".into(),
            password: "s3cret".into(),
        }
    }

    #[test]
    fn merges_logins_into_the_host_config() {
        let host = json!({
            "auths": {"other.io": {"auth": "keep"}},
            "credsStore": "pass",
            "credHelpers": {"ghcr.io": "gh"},
            "currentContext": "remote",
            "proxies": {"default": {"httpProxy": "http://proxy"}}
        });
        let out = merge_logins(
            Some(host),
            Some(Path::new("/root/.docker")),
            &[login("ghcr.io"), login("docker.io")],
        );
        let token = STANDARD.encode("bot:s3cret");
        assert_eq!(out["auths"]["other.io"]["auth"], "keep");
        assert_eq!(out["auths"]["ghcr.io"]["auth"], token.as_str());
        assert_eq!(
            out["auths"]["https://index.docker.io/v1/"]["auth"],
            token.as_str()
        );
        assert_eq!(out["credHelpers"]["ghcr.io"], "");
        assert_eq!(out["credHelpers"]["https://index.docker.io/v1/"], "");
        assert_eq!(out["credsStore"], "pass");
        assert_eq!(out["proxies"]["default"]["httpProxy"], "http://proxy");
        assert!(out.get("currentContext").is_none());
        assert_eq!(out["cliPluginsExtraDirs"][0], "/root/.docker/cli-plugins");
    }

    #[test]
    fn writes_a_private_config_and_removes_it() {
        let parent = std::env::temp_dir().join(format!("fn-regcfg-{}", uuid::Uuid::now_v7()));
        assert!(RegistryConfig::write(&parent, &[]).unwrap().is_none());
        let config = RegistryConfig::write(&parent, &[login("ghcr.io")])
            .unwrap()
            .unwrap();
        let file = config.dir.join("config.json");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir = config.dir.clone();
        drop(config);
        assert!(!dir.exists());
        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn splits_tags() {
        assert_eq!(split_tag("nginx"), ("nginx", "latest"));
        assert_eq!(split_tag("nginx:1.27"), ("nginx", "1.27"));
        assert_eq!(split_tag("ghcr.io:443/a/b:v1"), ("ghcr.io:443/a/b", "v1"));
        assert_eq!(
            split_tag("localhost:5000/app"),
            ("localhost:5000/app", "latest")
        );
        assert_eq!(split_tag("a/b@sha256:abc"), ("a/b@sha256:abc", ""));
    }
}
