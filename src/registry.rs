//! Private registry logins: host normalization and lookup for deployments.

use crate::api::AppState;
use crate::auth::crypto::aad;
use crate::error::{AppError, AppResult};
use crate::executor::{DOCKER_HUB, RegistryAuth};

/// Normalize a registry host typed by a user (`https://GHCR.io/` -> `ghcr.io`).
/// Docker Hub's aliases become `docker.io`.
pub fn normalize_host(value: &str) -> AppResult<String> {
    let value = value.trim();
    let value = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .unwrap_or(value);
    let host = value.trim_end_matches('/').to_ascii_lowercase();
    let host = hub_alias(&host).unwrap_or(host);
    let ok = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
        && !host.starts_with(['.', '-', ':'])
        && is_registry_host(&host);
    if ok {
        Ok(host)
    } else {
        Err(AppError::validation(
            "invalid registry host (use e.g. ghcr.io, registry.gitlab.com or docker.io)",
        ))
    }
}

/// Registry host an image is pulled from (`docker.io` when the image names none).
pub fn image_host(image: &str) -> String {
    match image.split_once('/') {
        Some((first, _)) if is_registry_host(first) => {
            let host = first.to_ascii_lowercase();
            hub_alias(&host).unwrap_or(host)
        }
        _ => DOCKER_HUB.to_string(),
    }
}

/// Docker's rule: the first path component is a registry host if it contains '.' or
/// ':' or is `localhost`; otherwise it is a Docker Hub namespace.
fn is_registry_host(component: &str) -> bool {
    component.contains(['.', ':']) || component == "localhost"
}

fn hub_alias(host: &str) -> Option<String> {
    matches!(host, "index.docker.io" | "registry-1.docker.io").then(|| DOCKER_HUB.to_string())
}

/// Every configured login, decrypted.
pub async fn logins(state: &AppState) -> AppResult<Vec<RegistryAuth>> {
    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT id, host, username, password_enc FROM registries ORDER BY host")
            .fetch_all(&state.db)
            .await?;
    rows.into_iter()
        .map(|(id, host, username, password_enc)| {
            let password = state
                .cipher
                .decrypt(&password_enc, &aad("registries", &id, "password_enc"))?;
            Ok(RegistryAuth {
                host,
                username,
                password,
            })
        })
        .collect()
}

/// The login for `image`'s registry, if one is configured.
pub async fn login_for_image(state: &AppState, image: &str) -> AppResult<Option<RegistryAuth>> {
    let host = image_host(image);
    Ok(logins(state).await?.into_iter().find(|l| l.host == host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hosts() {
        assert_eq!(normalize_host(" https://GHCR.io/ ").unwrap(), "ghcr.io");
        assert_eq!(
            normalize_host("registry.example.com:5000").unwrap(),
            "registry.example.com:5000"
        );
        assert_eq!(normalize_host("localhost:5000").unwrap(), "localhost:5000");
        assert_eq!(normalize_host("index.docker.io").unwrap(), "docker.io");
        assert_eq!(normalize_host("docker.io").unwrap(), "docker.io");
        for bad in ["", "myorg", "ghcr.io/org", "-x.io", "a b.io", "https://"] {
            assert!(normalize_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_the_registry_of_an_image() {
        assert_eq!(image_host("nginx"), "docker.io");
        assert_eq!(image_host("nginx:1.27"), "docker.io");
        assert_eq!(image_host("myorg/app:v1"), "docker.io");
        assert_eq!(image_host("ghcr.io/org/app:v1"), "ghcr.io");
        assert_eq!(image_host("localhost:5000/app"), "localhost:5000");
        assert_eq!(
            image_host("registry-1.docker.io/library/nginx"),
            "docker.io"
        );
        assert_eq!(image_host("nginx@sha256:abc"), "docker.io");
    }
}
