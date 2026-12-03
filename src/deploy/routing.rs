//! Builds a node's complete proxy state from SQLite (the single source of truth) and
//! pushes it through the node's executor. Serialized per node so concurrent changes
//! can never overwrite each other with stale route sets.

use std::collections::HashSet;

use sqlx::SqlitePool;

use crate::api::AppState;
use crate::db::get_setting;
use crate::error::AppResult;
use crate::executor::{BasicAuth, ProxyConfig, ProxyRoute, compose_container_name, container_name};
use crate::validate;

pub const ROOT_DOMAIN: &str = "root_domain";

/// The panel hostname is fixed to the `hero` subdomain of the configured root.
pub async fn panel_domain(db: &SqlitePool) -> sqlx::Result<Option<String>> {
    Ok(get_setting(db, ROOT_DOMAIN)
        .await?
        .map(|root| format!("hero.{root}")))
}

/// The ACME contact is the email used to register the admin account.
pub async fn acme_email(db: &SqlitePool) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT email FROM users ORDER BY created_at LIMIT 1")
        .fetch_optional(db)
        .await
}

/// Decides each exposed app's default hostname, `<name>.<root_domain>`. Hostnames that
/// are already the panel domain or someone's custom domain are never a default: an
/// explicit claim always wins over a derived one.
pub struct PublicNames {
    root: Option<String>,
    reserved: HashSet<String>,
}

impl PublicNames {
    pub async fn load(db: &SqlitePool) -> sqlx::Result<Self> {
        let mut reserved: HashSet<String> = sqlx::query_scalar("SELECT hostname FROM domains")
            .fetch_all(db)
            .await?
            .into_iter()
            .collect();
        reserved.extend(panel_domain(db).await?);
        Ok(Self {
            root: get_setting(db, ROOT_DOMAIN).await?,
            reserved,
        })
    }

    /// `<name>.<root>`, whether or not something else already claims it.
    pub fn candidate(&self, app_name: &str) -> Option<String> {
        let root = self.root.as_deref()?;
        let hostname = format!("{app_name}.{root}");
        validate::hostname(&hostname).ok().map(|()| hostname)
    }

    /// The default hostname the app is actually served on, if any.
    pub fn default_for(&self, app_name: &str) -> Option<String> {
        self.candidate(app_name)
            .filter(|h| !self.reserved.contains(h))
    }

    /// Every public hostname of an app: the default one first, then its custom domains.
    /// Empty when the app is not exposed.
    pub fn hostnames(&self, app_name: &str, exposed: bool, custom: &[String]) -> Vec<String> {
        if !exposed {
            return vec![];
        }
        self.default_for(app_name)
            .into_iter()
            .chain(custom.iter().cloned())
            .collect()
    }
}

#[derive(sqlx::FromRow)]
struct RoutedApp {
    id: String,
    name: String,
    resource_name: String,
    active_deployment_id: String,
    container_port: i64,
    deploy_type: String,
    compose_service: Option<String>,
    basic_auth_user: Option<String>,
    basic_auth_hash: Option<String>,
}

#[derive(Clone, sqlx::FromRow)]
struct RoutedDomain {
    app_id: String,
    hostname: String,
    force_https: bool,
    redirect_to: Option<String>,
}

pub async fn sync_node(state: &AppState, node_id: &str) -> AppResult<()> {
    let lock = state.proxy_locks.get(node_id);
    let _guard = lock.lock().await;

    let apps = sqlx::query_as::<_, RoutedApp>(
        // A preview is behind its parent's password, so the parent's changes apply to it.
        "SELECT a.id, a.name, a.resource_name, a.active_deployment_id, a.container_port, \
         a.deploy_type, a.compose_service, \
         CASE WHEN a.preview_of IS NULL THEN a.basic_auth_user ELSE p.basic_auth_user END \
           AS basic_auth_user, \
         CASE WHEN a.preview_of IS NULL THEN a.basic_auth_hash ELSE p.basic_auth_hash END \
           AS basic_auth_hash \
         FROM apps a LEFT JOIN apps p ON p.id = a.preview_of \
         WHERE a.node_id = ? AND a.active_deployment_id IS NOT NULL AND a.exposed = 1 \
         ORDER BY a.name",
    )
    .bind(node_id)
    .fetch_all(&state.db)
    .await?;
    let custom = sqlx::query_as::<_, RoutedDomain>(
        "SELECT d.app_id, d.hostname, d.force_https, d.redirect_to FROM domains d \
         JOIN apps a ON a.id = d.app_id WHERE a.node_id = ? ORDER BY d.hostname",
    )
    .bind(node_id)
    .fetch_all(&state.db)
    .await?;
    let names = PublicNames::load(&state.db).await?;

    let mut routes = Vec::new();
    for app in apps {
        let container = if app.deploy_type == "compose" {
            // Compose apps are routed through their exposed service only.
            let Some(service) = app.compose_service.as_deref() else {
                continue;
            };
            compose_container_name(&app.resource_name, service)
        } else {
            container_name(&app.resource_name, &app.active_deployment_id)
        };
        let upstream = format!("{container}:{}", app.container_port);
        let basic_auth = match (app.basic_auth_user, app.basic_auth_hash) {
            (Some(username), Some(hash)) => Some(BasicAuth { username, hash }),
            _ => None,
        };
        let hosts: Vec<RoutedDomain> = names
            .default_for(&app.name)
            .map(|hostname| RoutedDomain {
                app_id: app.id.clone(),
                hostname,
                force_https: true,
                redirect_to: None,
            })
            .into_iter()
            .chain(custom.iter().filter(|d| d.app_id == app.id).cloned())
            .collect();
        for host in &hosts {
            routes.push(ProxyRoute {
                hostnames: vec![host.hostname.clone()],
                upstream: upstream.clone(),
                force_https: host.force_https,
                redirect_to: redirect_origin(host, &hosts),
                basic_auth: basic_auth.clone(),
            });
        }
    }
    routes.sort_by(|a, b| a.hostnames.cmp(&b.hostnames));

    // The panel is served by the control plane's own node.
    let (panel_hostname, acme_email) = if node_id == "local" {
        (panel_domain(&state.db).await?, acme_email(&state.db).await?)
    } else {
        (None, None)
    };

    let config = ProxyConfig {
        routes,
        panel_hostname,
        acme_email,
    };
    state
        .registry
        .get(node_id)?
        .sync_proxy_routes(&config)
        .await
}

/// Where a redirecting domain points, as an origin. A target that is no longer served
/// by the app (the root domain changed, say) never strands the domain: it is served.
fn redirect_origin(host: &RoutedDomain, hosts: &[RoutedDomain]) -> Option<String> {
    let target = host.redirect_to.as_deref()?;
    match hosts
        .iter()
        .find(|t| t.hostname == target && t.redirect_to.is_none())
    {
        Some(t) => Some(format!(
            "{}://{target}",
            if t.force_https { "https" } else { "http" }
        )),
        None => {
            tracing::warn!(
                domain = %host.hostname,
                target,
                "redirect target is not served by the app; serving the domain instead"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain(hostname: &str, force_https: bool, redirect_to: Option<&str>) -> RoutedDomain {
        RoutedDomain {
            app_id: "a".into(),
            hostname: hostname.into(),
            force_https,
            redirect_to: redirect_to.map(Into::into),
        }
    }

    #[test]
    fn redirects_only_to_served_hostnames() {
        let hosts = [
            domain("example.com", true, None),
            domain("plain.example.com", false, None),
            domain("www.example.com", true, Some("example.com")),
            domain("old.example.com", true, Some("plain.example.com")),
            domain("gone.example.com", true, Some("app.oldroot.com")),
            domain("chain.example.com", true, Some("www.example.com")),
        ];
        let origin = |i: usize| redirect_origin(&hosts[i], &hosts);
        assert_eq!(origin(0), None);
        assert_eq!(origin(2).as_deref(), Some("https://example.com"));
        assert_eq!(origin(3).as_deref(), Some("http://plain.example.com"));
        assert_eq!(origin(4), None);
        assert_eq!(origin(5), None);
    }
}
