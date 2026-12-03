mod common;

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use common::*;
use forgenerd::deploy::reconciler;
use forgenerd::executor::{BuildMethod, BuildSpec, ContainerAction, ContainerHealth};

/// The test project, created on first use.
async fn project(t: &TestApp, auth: &str) -> String {
    let existing = t.get("/api/v1/projects", Some(auth)).await.json();
    if let Some(id) = existing[0]["id"].as_str() {
        return id.to_string();
    }
    t.post("/api/v1/projects", json!({"name": "p"}), Some(auth))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn git_app(t: &TestApp, auth: &str) -> String {
    let pid = project(t, auth).await;
    let res = t
        .post(
            "/api/v1/apps",
            json!({
                "project_id": pid, "name": "api", "deploy_type": "git",
                "git_repo_url": "https://github.com/acme/api.git", "git_branch": "prod",
                "git_credential": "ghp_token", "container_port": 3000
            }),
            Some(auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let body = res.json();
    assert!(body.get("git_credential").is_none() && body.get("git_credential_enc").is_none());
    body["id"].as_str().unwrap().to_string()
}

async fn start_deploy(t: &TestApp, auth: &str, app_id: &str) -> String {
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/deploy"),
            json!({}),
            Some(auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    res.json()["deployment_id"].as_str().unwrap().to_string()
}

async fn deploy(t: &TestApp, auth: &str, app_id: &str) -> Value {
    let id = start_deploy(t, auth, app_id).await;
    t.wait_deployment(&id, auth).await
}

#[tokio::test]
async fn git_apps_validate_and_build() {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = project(&t, &auth).await;
    for (body, why) in [
        (
            json!({"project_id": pid, "name": "a", "deploy_type": "git"}),
            "missing repo",
        ),
        (
            json!({"project_id": pid, "name": "a", "deploy_type": "git", "git_repo_url": "file:///etc"}),
            "file url",
        ),
        (
            json!({"project_id": pid, "name": "a", "deploy_type": "git", "git_repo_url": "https://x.io/a/b", "git_branch": "a..b"}),
            "bad branch",
        ),
        (
            json!({"project_id": pid, "name": "a", "deploy_type": "git", "git_repo_url": "https://x.io/a/b", "build_method": "make"}),
            "bad method",
        ),
    ] {
        assert_eq!(
            t.post("/api/v1/apps", body, Some(&auth)).await.status,
            StatusCode::BAD_REQUEST,
            "{why}"
        );
    }

    let app_id = git_app(&t, &auth).await;
    let dep = deploy(&t, &auth, &app_id).await;
    assert_eq!(dep["status"], "healthy");
    assert_eq!(dep["commit_sha"], "abc123");
    assert_eq!(
        dep["image_ref"],
        format!("forgenerd/api:{}", dep["id"].as_str().unwrap())
    );

    let builds = t.fake.builds.lock().unwrap().clone();
    match &builds[0] {
        BuildSpec::Git {
            repo_url,
            branch,
            credential,
            method,
            ..
        } => {
            assert_eq!(repo_url, "https://github.com/acme/api.git");
            assert_eq!(branch, "prod");
            assert_eq!(
                credential.as_deref(),
                Some("ghp_token"),
                "credential decrypted for the build"
            );
            assert_eq!(*method, BuildMethod::Dockerfile);
        }
        other => panic!("expected git build, got {other:?}"),
    }
    // Images are pruned after the deployment is marked healthy; wait for it.
    for _ in 0..200 {
        if !t.fake.pruned.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let pruned = t.fake.pruned.lock().unwrap().clone();
    assert_eq!(
        pruned,
        vec![(
            "api".to_string(),
            vec![dep["image_ref"].as_str().unwrap().to_string()]
        )]
    );

    // Git settings can change; image settings cannot be applied to git apps.
    let res = t
        .patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"git_branch": "main", "build_method": "railpack", "git_credential": null}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["redeploy_required"], true);
    assert_eq!(
        t.patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"image_name": "nginx"}),
            &auth
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    deploy(&t, &auth, &app_id).await;
    match &t.fake.builds.lock().unwrap()[1] {
        BuildSpec::Git {
            branch,
            credential,
            method,
            ..
        } => {
            assert_eq!(branch, "main");
            assert_eq!(*credential, None);
            assert_eq!(*method, BuildMethod::Railpack);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn git_apps_build_from_a_directory() {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = project(&t, &auth).await;
    let git = |dir: &str| {
        json!({
            "project_id": pid, "name": "mono", "deploy_type": "git",
            "git_repo_url": "https://github.com/acme/mono.git", "build_dir": dir
        })
    };
    for bad in ["/etc", "../other", "apps/../../x", "apps//api"] {
        let res = t.post("/api/v1/apps", git(bad), Some(&auth)).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad}: {}", res.text());
    }
    let res = t
        .post("/api/v1/apps", git("./apps/api/"), Some(&auth))
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let app_id = res.json()["id"].as_str().unwrap().to_string();
    let detail = t
        .get(&format!("/api/v1/apps/{app_id}"), Some(&auth))
        .await
        .json();
    assert_eq!(detail["build_dir"], "apps/api");

    let build_dir = |i: usize| match &t.fake.builds.lock().unwrap()[i] {
        BuildSpec::Git { build_dir, .. } => build_dir.clone(),
        other => panic!("{other:?}"),
    };
    deploy(&t, &auth, &app_id).await;
    assert_eq!(build_dir(0).as_deref(), Some("apps/api"));

    // Changing it needs a redeploy; an empty value builds from the root again.
    let res = t
        .patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"build_dir": "apps/web"}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["redeploy_required"], true);
    assert_eq!(res.json()["build_dir"], "apps/web");
    let res = t
        .patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"build_dir": ""}),
            &auth,
        )
        .await;
    assert_eq!(res.json()["build_dir"], Value::Null);
    deploy(&t, &auth, &app_id).await;
    assert_eq!(build_dir(1), None);
    assert_eq!(
        t.patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"build_dir": ".."}),
            &auth
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );

    // The deployment settings form sets it too; other app types reject it.
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/deployment"),
            json!({"deploy_type": "git", "git_repo_url": "https://github.com/acme/mono.git", "build_dir": "svc"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["build_dir"], "svc");
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/deployment"),
            json!({"deploy_type": "image", "image_name": "nginx"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.json()["build_dir"], Value::Null);
    assert_eq!(
        t.patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"build_dir": "x"}),
            &auth
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn chosen_env_vars_are_passed_to_builds() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    let path = format!("/api/v1/apps/{app_id}");
    let res = t
        .patch(
            &path,
            json!({"env": {
                "NEXT_PUBLIC_API": {"value": "https://api.example.com", "is_secret": false, "build": true},
                "TOKEN": {"value": "s3cret"}
            }}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let env = &res.json()["env"];
    assert_eq!(env[0]["key"], "NEXT_PUBLIC_API");
    assert_eq!(env[0]["build"], true);
    assert_eq!(env[1]["build"], false);

    let build_env = |i: usize| match &t.fake.builds.lock().unwrap()[i] {
        BuildSpec::Git { build_env, .. } => build_env.clone(),
        other => panic!("{other:?}"),
    };
    deploy(&t, &auth, &app_id).await;
    assert_eq!(
        build_env(0).into_iter().collect::<Vec<_>>(),
        [(
            "NEXT_PUBLIC_API".to_string(),
            "https://api.example.com".to_string()
        )]
    );

    // A stored secret can be passed to builds without sending its value again, and
    // its value stays hidden.
    let res = t
        .patch(&path, json!({"env": {"TOKEN": {"build": true}}}), &auth)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["env"][1]["build"], true);
    assert_eq!(res.json()["env"][1]["value"], Value::Null);
    deploy(&t, &auth, &app_id).await;
    assert_eq!(
        build_env(1).get("TOKEN").map(String::as_str),
        Some("s3cret")
    );

    // A new value replaces the variable: it is no longer passed unless asked again.
    let res = t
        .patch(
            &path,
            json!({"env": {"NEXT_PUBLIC_API": {"value": "https://v2.example.com", "is_secret": false}}}),
            &auth,
        )
        .await;
    assert_eq!(res.json()["env"][0]["build"], false);

    for (env, why) in [
        (
            json!({"DOCKER_HOST": {"value": "tcp://evil:2375", "build": true}}),
            "docker",
        ),
        (json!({"path": {"value": "/tmp", "build": true}}), "PATH"),
        (json!({"TOKEN": {"is_secret": false}}), "reveal a secret"),
        (json!({"TOKEN": {}}), "nothing to change"),
        (
            json!({"MISSING": {"build": true}}),
            "no value for a new variable",
        ),
    ] {
        let res = t.patch(&path, json!({"env": env}), &auth).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{why}: {}", res.text());
    }
    // Rejected changes leave the variable as it was.
    let detail = t.get(&path, Some(&auth)).await.json();
    assert_eq!(detail["env"][1]["key"], "TOKEN");
    assert_eq!(detail["env"][1]["is_secret"], true);
    assert_eq!(detail["env"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn rollback_reuses_previous_image() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    let first = deploy(&t, &auth, &app_id).await;
    let second = deploy(&t, &auth, &app_id).await;
    let first_id = first["id"].as_str().unwrap();
    let second_id = second["id"].as_str().unwrap();

    let live = t
        .post(
            &format!("/api/v1/deployments/{second_id}/rollback"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(live.status, StatusCode::CONFLICT, "already live");

    let res = t
        .post(
            &format!("/api/v1/deployments/{first_id}/rollback"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let rb_id = res.json()["deployment_id"].as_str().unwrap().to_string();
    let rb = t.wait_deployment(&rb_id, &auth).await;
    assert_eq!(rb["status"], "healthy");
    assert_eq!(rb["image_ref"], first["image_ref"]);
    assert_eq!(rb["commit_sha"], "abc123");
    assert_eq!(
        t.fake.builds.lock().unwrap().len(),
        2,
        "rollback does not rebuild"
    );

    let replaced = t
        .get(&format!("/api/v1/deployments/{second_id}"), Some(&auth))
        .await
        .json();
    assert_eq!(replaced["status"], "rolled_back");
    let app = t
        .get(&format!("/api/v1/apps/{app_id}"), Some(&auth))
        .await
        .json();
    assert_eq!(app["active_deployment_id"], rb_id);
    let log = t
        .get(&format!("/api/v1/deployments/{rb_id}/log"), Some(&auth))
        .await
        .text();
    assert!(log.contains("rolling back to image"), "{log}");

    // Failed deployments are not rollback targets.
    t.fake.set_unhealthy(true);
    let failed = deploy(&t, &auth, &app_id).await;
    let res = t
        .post(
            &format!(
                "/api/v1/deployments/{}/rollback",
                failed["id"].as_str().unwrap()
            ),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn queued_builds_collapse() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;

    let hold = t.fake.hold_builds.lock().await;
    let running = start_deploy(&t, &auth, &app_id).await;
    // Wait until the first deployment holds the app lock and is building.
    for _ in 0..100 {
        let d = t
            .get(&format!("/api/v1/deployments/{running}"), Some(&auth))
            .await
            .json();
        if d["status"] == "building" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let queued = start_deploy(&t, &auth, &app_id).await;
    let again = start_deploy(&t, &auth, &app_id).await;
    assert_ne!(running, queued);
    assert_eq!(queued, again, "a second request joins the queued build");
    drop(hold);

    assert_eq!(
        t.wait_deployment(&running, &auth).await["status"],
        "healthy"
    );
    assert_eq!(t.wait_deployment(&queued, &auth).await["status"], "healthy");
    assert_eq!(t.fake.builds.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn container_actions_wait_for_running_deployments() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    deploy(&t, &auth, &app_id).await;

    let hold = t.fake.hold_builds.lock().await;
    let pending = start_deploy(&t, &auth, &app_id).await;
    let stop = t
        .post(
            &format!("/api/v1/apps/{app_id}/stop"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(stop.status, StatusCode::CONFLICT, "{}", stop.text());
    assert!(stop.text().contains("deployment is in progress"));
    assert!(t.fake.actions.lock().unwrap().is_empty());
    drop(hold);

    assert_eq!(
        t.wait_deployment(&pending, &auth).await["status"],
        "healthy"
    );
    let stop = t
        .post(
            &format!("/api/v1/apps/{app_id}/stop"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(stop.status, StatusCode::OK);
    assert_eq!(stop.json()["status"], "stopped");
}

fn sign(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

async fn webhook(t: &TestApp, app_id: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut req = axum::http::Request::post(format!("/webhooks/git/{app_id}"))
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    t.send(req.body(axum::body::Body::from(body.to_string())).unwrap())
        .await
}

async fn deploy_hook(t: &TestApp, app_id: &str, authorization: Option<&str>) -> Resp {
    let mut req = axum::http::Request::post(format!("/webhooks/deploy/{app_id}"));
    if let Some(value) = authorization {
        req = req.header("authorization", value);
    }
    t.send(req.body(axum::body::Body::empty()).unwrap()).await
}

#[tokio::test]
async fn deploy_hooks_let_ci_deploy_one_app() {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = project(&t, &auth).await;
    let create = |body: Value| {
        let t = &t;
        let auth = &auth;
        async move {
            let res = t.post("/api/v1/apps", body, Some(auth)).await;
            assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
            res.json()["id"].as_str().unwrap().to_string()
        }
    };
    let app_id = create(
        json!({"project_id": pid, "name": "web", "deploy_type": "image", "image_name": "nginx"}),
    )
    .await;
    let info = t
        .get(&format!("/api/v1/apps/{app_id}/webhook"), Some(&auth))
        .await
        .json();
    assert_eq!(info["path"], Value::Null);
    assert_eq!(info["deploy_path"], format!("/webhooks/deploy/{app_id}"));
    let secret = info["secret"].as_str().unwrap().to_string();
    // The secret is created once and kept.
    let again = t
        .get(&format!("/api/v1/apps/{app_id}/webhook"), Some(&auth))
        .await
        .json();
    assert_eq!(again["secret"], secret.as_str());

    let bearer = format!("Bearer {secret}");
    for (id, authorization, why) in [
        (app_id.as_str(), None, "no token"),
        (app_id.as_str(), Some("Bearer wrong"), "wrong token"),
        (app_id.as_str(), Some(secret.as_str()), "no scheme"),
        ("no-such-app", Some(bearer.as_str()), "unknown app"),
    ] {
        assert_eq!(
            deploy_hook(&t, id, authorization).await.status,
            StatusCode::NOT_FOUND,
            "{why}"
        );
    }
    assert!(t.deployment_ids(&app_id).await.is_empty());
    // The deploy hook is not a git push webhook.
    assert_eq!(
        webhook(&t, &app_id, &[("x-gitlab-token", &secret)], "{}")
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    let res = deploy_hook(&t, &app_id, Some(&bearer)).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let dep = res.json()["deployment_id"].as_str().unwrap().to_string();
    assert_eq!(t.wait_deployment(&dep, &auth).await["status"], "healthy");

    // Changing the deployment method keeps the secret CI is configured with.
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/deployment"),
            json!({"deploy_type": "compose", "compose_yaml": "services:\n  web:\n    image: nginx\n"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let res = deploy_hook(&t, &app_id, Some(&bearer)).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());

    // Rotating the secret refuses the old one on both hooks at once.
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/webhook/rotate"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let rotated = res.json()["secret"].as_str().unwrap().to_string();
    assert_ne!(rotated, secret);
    assert_eq!(
        t.get(&format!("/api/v1/apps/{app_id}/webhook"), Some(&auth))
            .await
            .json()["secret"],
        rotated.as_str()
    );
    assert_eq!(
        deploy_hook(&t, &app_id, Some(&bearer)).await.status,
        StatusCode::NOT_FOUND
    );
    let res = deploy_hook(&t, &app_id, Some(&format!("Bearer {rotated}"))).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    assert_eq!(
        t.post(
            &format!("/api/v1/apps/{app_id}/webhook/rotate"),
            json!({}),
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );

    // Draft apps have nothing to deploy.
    let draft = create(json!({"project_id": pid, "name": "draft"})).await;
    let res = t
        .get(&format!("/api/v1/apps/{draft}/webhook"), Some(&auth))
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    let res = t
        .post(
            &format!("/api/v1/apps/{draft}/webhook/rotate"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn git_webhooks_verify_and_filter_branch() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    let info = t
        .get(&format!("/api/v1/apps/{app_id}/webhook"), Some(&auth))
        .await
        .json();
    assert_eq!(info["path"], format!("/webhooks/git/{app_id}"));
    let secret = info["secret"].as_str().unwrap().to_string();

    let push = r#"{"ref":"refs/heads/prod","after":"abc"}"#;
    assert_eq!(
        webhook(
            &t,
            &app_id,
            &[("x-hub-signature-256", &sign("wrong", push))],
            push
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        webhook(&t, &app_id, &[], push).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        webhook(
            &t,
            "no-such-app",
            &[("x-hub-signature-256", &sign(&secret, push))],
            push
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    let ping = r#"{"zen":"hi"}"#;
    let res = webhook(
        &t,
        &app_id,
        &[
            ("x-hub-signature-256", &sign(&secret, ping)),
            ("x-github-event", "ping"),
        ],
        ping,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);

    let other = r#"{"ref":"refs/heads/main"}"#;
    let res = webhook(
        &t,
        &app_id,
        &[("x-hub-signature-256", &sign(&secret, other))],
        other,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.json()["ignored"].is_string());
    assert!(t.fake.builds.lock().unwrap().is_empty());

    let res = webhook(
        &t,
        &app_id,
        &[
            ("x-hub-signature-256", &sign(&secret, push)),
            ("x-github-event", "push"),
        ],
        push,
    )
    .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let dep_id = res.json()["deployment_id"].as_str().unwrap().to_string();
    assert_eq!(t.wait_deployment(&dep_id, &auth).await["status"], "healthy");

    let res = webhook(
        &t,
        &app_id,
        &[("x-gitlab-token", &secret), ("x-gitlab-event", "Push Hook")],
        push,
    )
    .await;
    assert_eq!(res.status, StatusCode::ACCEPTED);

    // Saving the git settings again keeps the secret the git host is configured with.
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/deployment"),
            json!({"deploy_type": "git", "git_repo_url": "https://github.com/acme/api2.git", "git_branch": "prod"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let info = t
        .get(&format!("/api/v1/apps/{app_id}/webhook"), Some(&auth))
        .await
        .json();
    assert_eq!(info["secret"], secret.as_str());

    // A rotated secret stops signatures made with the old one.
    let rotated = t
        .post(
            &format!("/api/v1/apps/{app_id}/webhook/rotate"),
            json!({}),
            Some(&auth),
        )
        .await
        .json()["secret"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        webhook(
            &t,
            &app_id,
            &[("x-hub-signature-256", &sign(&secret, push))],
            push
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        webhook(
            &t,
            &app_id,
            &[("x-hub-signature-256", &sign(&rotated, push))],
            push
        )
        .await
        .status,
        StatusCode::ACCEPTED
    );

    // Image apps have a deploy hook but no git push webhook.
    let pid = t.get("/api/v1/projects", Some(&auth)).await.json()[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let img = t
        .post(
            "/api/v1/apps",
            json!({"project_id": pid, "name": "img", "image_name": "nginx"}),
            Some(&auth),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let img_hook = t
        .get(&format!("/api/v1/apps/{img}/webhook"), Some(&auth))
        .await
        .json();
    assert_eq!(img_hook["path"], Value::Null);
    assert_eq!(
        webhook(&t, &img, &[("x-gitlab-token", &secret)], push)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

/// Local HTTP endpoint that records notification payloads.
async fn notification_sink() -> (String, Arc<Mutex<Vec<Value>>>) {
    let received = Arc::new(Mutex::new(Vec::new()));
    let store = received.clone();
    let app = axum::Router::new().route(
        "/hook/secret-path",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let store = store.clone();
            async move {
                store.lock().unwrap().push(body);
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook/secret-path", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, received)
}

async fn wait_for(received: &Arc<Mutex<Vec<Value>>>, n: usize) -> Vec<Value> {
    for _ in 0..200 {
        if received.lock().unwrap().len() >= n {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    received.lock().unwrap().clone()
}

#[tokio::test]
async fn telegram_target_validates_credentials_and_hides_destination() {
    let t = test_app().await;
    let auth = t.admin().await;
    let path = "/api/v1/notifications";
    for (token, chat, expected) in [
        ("123:test", "-100234", StatusCode::CREATED),
        ("123:test", "@channel_name", StatusCode::CREATED),
        ("123:test", "123&other=value", StatusCode::BAD_REQUEST),
        ("123:test/path", "123", StatusCode::BAD_REQUEST),
    ] {
        let response = t
            .post(
                path,
                json!({"kind":"telegram", "bot_token":token, "chat_id":chat}),
                Some(&auth),
            )
            .await;
        assert_eq!(response.status, expected);
    }
    let targets = t.get(path, Some(&auth)).await.json();
    assert_eq!(targets.as_array().unwrap().len(), 2);
    for target in targets.as_array().unwrap() {
        assert_eq!(target["kind"], "telegram");
        assert_eq!(target["host"], "api.telegram.org");
    }
    for secret in ["123:test", "-100234", "@channel_name"] {
        assert!(!targets.to_string().contains(secret));
    }
}

#[tokio::test]
async fn reconciler_tracks_health_and_notifies() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (url, received) = notification_sink().await;

    assert_eq!(
        t.post(
            "/api/v1/notifications",
            json!({"kind": "sms", "url": url}),
            Some(&auth)
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        t.post(
            "/api/v1/notifications",
            json!({"kind": "generic", "url": url}),
            Some(&auth)
        )
        .await
        .status,
        StatusCode::CREATED
    );
    let targets = t.get("/api/v1/notifications", Some(&auth)).await.json();
    assert!(
        !targets.to_string().contains("secret-path"),
        "URL paths (secrets) are not returned"
    );
    let target_id = targets[0]["id"].as_str().unwrap();
    assert_eq!(
        t.post(
            &format!("/api/v1/notifications/{target_id}/test"),
            json!({}),
            Some(&auth)
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(wait_for(&received, 1).await.len(), 1);

    let app_id = git_app(&t, &auth).await;
    let dep = deploy(&t, &auth, &app_id).await;
    let dep_id = dep["id"].as_str().unwrap().to_string();
    let container = |running: bool, restarts: i64| ContainerHealth {
        id: fake_container_id(&dep_id),
        app_id: app_id.clone(),
        name: fake_container_id(&dep_id),
        deployment_id: dep_id.clone(),
        running,
        restarting: false,
        restart_count: restarts,
        health: None,
        ip: None,
    };
    let status = || async {
        t.get(&format!("/api/v1/apps/{app_id}"), Some(&auth))
            .await
            .json()["status"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let mut memory = reconciler::Memory::default();

    *t.fake.containers.lock().unwrap() = vec![container(true, 0)];
    reconciler::reconcile_node(&t.state, "local", &mut memory)
        .await
        .unwrap();
    assert_eq!(status().await, "running");

    *t.fake.containers.lock().unwrap() = vec![container(true, 2)];
    reconciler::reconcile_node(&t.state, "local", &mut memory)
        .await
        .unwrap();
    assert_eq!(status().await, "unhealthy");
    let events = wait_for(&received, 2).await;
    assert_eq!(events[1]["to"], "unhealthy");
    assert!(events[1]["detail"].as_str().unwrap().contains("crash loop"));

    reconciler::reconcile_node(&t.state, "local", &mut memory)
        .await
        .unwrap();
    assert_eq!(status().await, "running", "stable restart count: recovered");

    // A vanished container is recreated from the active deployment's image.
    let before = t.deployment_ids(&app_id).await;
    let builds = t.fake.builds.lock().unwrap().len();
    t.fake.containers.lock().unwrap().clear();
    reconciler::reconcile_node(&t.state, "local", &mut memory)
        .await
        .unwrap();
    let events = wait_for(&received, 4).await;
    assert_eq!(events[3]["to"], "failed");
    assert!(events[3]["detail"].as_str().unwrap().contains("recreating"));
    let after = t.deployment_ids(&app_id).await;
    assert_eq!(after.len(), before.len() + 1);
    let recovery = t.wait_deployment(after.last().unwrap(), &auth).await;
    assert_eq!(recovery["status"], "healthy");
    assert_eq!(recovery["image_ref"], dep["image_ref"]);
    assert_eq!(t.fake.builds.lock().unwrap().len(), builds, "no rebuild");
    assert_eq!(status().await, "running");
    let events = wait_for(&received, 5).await;
    assert_eq!(events[4]["from"], "failed");
    assert_eq!(events[4]["to"], "running");
    assert!(events[4]["detail"].as_str().unwrap().contains("recreated"));
    let original = t
        .get(&format!("/api/v1/deployments/{dep_id}"), Some(&auth))
        .await
        .json();
    assert_eq!(
        original["status"], "healthy",
        "a recovery is not a rollback"
    );

    // Stopped apps are left alone.
    t.post(
        &format!("/api/v1/apps/{app_id}/stop"),
        json!({}),
        Some(&auth),
    )
    .await;
    *t.fake.containers.lock().unwrap() = vec![container(false, 2)];
    reconciler::reconcile_node(&t.state, "local", &mut memory)
        .await
        .unwrap();
    assert_eq!(status().await, "stopped");
}

async fn tick(t: &TestApp, memory: &mut reconciler::Memory) {
    reconciler::reconcile_node(&t.state, "local", memory)
        .await
        .unwrap();
}

async fn app_status(t: &TestApp, auth: &str, app_id: &str) -> String {
    t.get(&format!("/api/v1/apps/{app_id}"), Some(auth))
        .await
        .json()["status"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn self_healing_restarts_hung_and_stopped_containers() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    let dep_id = deploy(&t, &auth, &app_id).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let cid = fake_container_id(&dep_id);
    let container = |running: bool| ContainerHealth {
        id: cid.clone(),
        app_id: app_id.clone(),
        name: cid.clone(),
        deployment_id: dep_id.clone(),
        running,
        restarting: false,
        restart_count: 0,
        health: None,
        ip: Some("10.0.0.2".into()),
    };
    let actions = || t.fake.actions.lock().unwrap().clone();
    let mut memory = reconciler::Memory::default();

    // Running but not answering HTTP: a blip is tolerated, a persistent failure restarts it.
    *t.fake.containers.lock().unwrap() = vec![container(true)];
    t.fake.set_unhealthy(true);
    for _ in 0..2 {
        tick(&t, &mut memory).await;
        assert_eq!(app_status(&t, &auth, &app_id).await, "running");
        assert!(actions().is_empty());
    }
    tick(&t, &mut memory).await;
    assert_eq!(app_status(&t, &auth, &app_id).await, "unhealthy");
    assert!(matches!(&actions()[..], [(id, ContainerAction::Restart)] if *id == cid));

    t.fake.set_unhealthy(false);
    tick(&t, &mut memory).await;
    assert_eq!(app_status(&t, &auth, &app_id).await, "running");

    // Stopped outside forgenerd: started again.
    *t.fake.containers.lock().unwrap() = vec![container(false)];
    tick(&t, &mut memory).await;
    assert_eq!(app_status(&t, &auth, &app_id).await, "unhealthy");
    assert!(matches!(actions().last(), Some((id, ContainerAction::Start)) if *id == cid));

    // Docker's restart backoff is a crash loop, not a stop: left to Docker.
    let mut looping = container(false);
    looping.restarting = true;
    *t.fake.containers.lock().unwrap() = vec![looping];
    let before = actions().len();
    tick(&t, &mut memory).await;
    assert_eq!(actions().len(), before);

    // A Stop waits while self-healing holds the app's container lock, and healing
    // leaves the app alone once it is stopped.
    let lock = t.state.container_locks.get(&app_id);
    let guard = lock.lock().await;
    let stop = {
        let (app, path, cookie) = (
            t.app.clone(),
            format!("/api/v1/apps/{app_id}/stop"),
            auth.clone(),
        );
        tokio::spawn(async move {
            let (name, value) = auth_header(&cookie);
            let req = axum::http::Request::post(path)
                .header(name, value)
                .header("content-type", "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            tower::ServiceExt::oneshot(app, req).await.unwrap().status()
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!stop.is_finished(), "stop waits for the container lock");
    drop(guard);
    assert_eq!(stop.await.unwrap(), StatusCode::OK);
    *t.fake.containers.lock().unwrap() = vec![container(false)];
    let before = actions().len();
    tick(&t, &mut memory).await;
    assert_eq!(actions().len(), before);
    assert_eq!(app_status(&t, &auth, &app_id).await, "stopped");
}

#[tokio::test]
async fn self_healing_gives_up_after_repeated_failures() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (url, received) = notification_sink().await;
    t.post(
        "/api/v1/notifications",
        json!({"kind": "generic", "url": url}),
        Some(&auth),
    )
    .await;
    let app_id = git_app(&t, &auth).await;
    deploy(&t, &auth, &app_id).await;
    let mut memory = reconciler::Memory::default();

    // The container is gone and every recreation fails its health gate.
    t.fake.set_unhealthy(true);
    for attempt in 1..=5 {
        tick(&t, &mut memory).await;
        let ids = t.deployment_ids(&app_id).await;
        assert_eq!(ids.len(), 1 + attempt);
        let recovery = t.wait_deployment(ids.last().unwrap(), &auth).await;
        assert_eq!(recovery["status"], "failed");
        assert_eq!(app_status(&t, &auth, &app_id).await, "failed");
    }
    tick(&t, &mut memory).await;
    tick(&t, &mut memory).await;
    assert_eq!(t.deployment_ids(&app_id).await.len(), 6, "no more attempts");
    let events = wait_for(&received, 2).await;
    assert_eq!(
        events.len(),
        2,
        "one notification per state, not per attempt"
    );
    assert!(events[1]["detail"].as_str().unwrap().contains("gave up"));

    // A new deployment starts healing over.
    t.fake.set_unhealthy(false);
    deploy(&t, &auth, &app_id).await;
    tick(&t, &mut memory).await;
    assert_eq!(t.deployment_ids(&app_id).await.len(), 8);
}

#[tokio::test]
async fn orphaned_containers_are_removed_at_startup() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    let dep = deploy(&t, &auth, &app_id).await;
    let live = dep["id"].as_str().unwrap().to_string();
    let c = |dep: &str| ContainerHealth {
        id: fake_container_id(dep),
        app_id: app_id.clone(),
        name: fake_container_id(dep),
        deployment_id: dep.to_string(),
        running: true,
        restarting: false,
        restart_count: 0,
        health: None,
        ip: None,
    };
    *t.fake.containers.lock().unwrap() = vec![c(&live), c("orphan-candidate")];
    let removed = reconciler::remove_orphans(&t.state).await.unwrap();
    assert_eq!(removed, 1);
    assert_eq!(
        t.fake.removed(),
        vec![fake_container_id("orphan-candidate")]
    );
}

#[tokio::test]
async fn deployment_logs_stream_over_websocket() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    let t = test_app().await;
    let auth = t.admin().await;
    let app_id = git_app(&t, &auth).await;
    let dep_id = deploy(&t, &auth, &app_id).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = t.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cookie = auth.strip_prefix("cookie:").unwrap().to_string();
    let request = |origin: &str| {
        let mut req = format!("ws://{addr}/api/v1/deployments/{dep_id}/logs")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert("cookie", cookie.parse().unwrap());
        req.headers_mut().insert("origin", origin.parse().unwrap());
        req
    };

    // Cross-site origin is refused.
    match tokio_tungstenite::connect_async(request("https://evil.example")).await {
        Err(tungstenite::Error::Http(res)) => assert_eq!(res.status(), 403),
        other => panic!("expected 403, got {:?}", other.map(|_| ())),
    }

    let (mut ws, _) = tokio_tungstenite::connect_async(request(&format!("http://{addr}")))
        .await
        .unwrap();
    let mut lines = Vec::new();
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            tungstenite::Message::Text(text) => lines.push(text.to_string()),
            tungstenite::Message::Close(_) => break,
            _ => {}
        }
    }
    let all = lines.join("\n");
    assert!(
        all.contains("fake clone https://github.com/acme/api.git"),
        "{all}"
    );
    assert!(all.contains("deployment healthy"), "{all}");
}

#[tokio::test]
async fn resource_limits_and_health_timeout_apply_to_new_containers() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app = git_app(&t, &auth).await;
    for (body, why) in [
        (json!({"memory_limit_mb": 4}), "memory too small"),
        (json!({"cpu_limit": 0}), "cpu zero"),
        (json!({"health_timeout_secs": 1}), "timeout too short"),
    ] {
        let res = t.patch(&format!("/api/v1/apps/{app}"), body, &auth).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{why}: {}", res.text());
    }
    let res = t
        .patch(
            &format!("/api/v1/apps/{app}"),
            json!({"memory_limit_mb": 256, "cpu_limit": 0.5, "health_timeout_secs": 120}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["memory_limit_mb"], 256);
    assert_eq!(res.json()["cpu_limit"], 0.5);
    assert_eq!(res.json()["health_timeout_secs"], 120);

    assert_eq!(deploy(&t, &auth, &app).await["status"], "healthy");
    {
        let started = t.fake.started.lock().unwrap();
        let spec = started.last().unwrap();
        assert_eq!(spec.memory_limit_mb, Some(256));
        assert_eq!(spec.cpu_limit, Some(0.5));
    }
    let stats = t
        .get(&format!("/api/v1/apps/{app}/stats"), Some(&auth))
        .await;
    assert_eq!(stats.status, StatusCode::OK);
    assert_eq!(stats.json().as_array().unwrap().len(), 1);

    // `null` removes a limit; changing limits needs a redeploy.
    let res = t
        .patch(
            &format!("/api/v1/apps/{app}"),
            json!({"memory_limit_mb": null, "health_timeout_secs": null}),
            &auth,
        )
        .await;
    assert_eq!(res.json()["memory_limit_mb"], Value::Null);
    assert_eq!(res.json()["cpu_limit"], 0.5);
    assert_eq!(res.json()["redeploy_required"], true);
}

#[tokio::test]
async fn release_command_gates_new_versions_only() {
    let t = test_app().await;
    let auth = t.admin().await;
    let app = git_app(&t, &auth).await;
    let res = t
        .patch(
            &format!("/api/v1/apps/{app}"),
            json!({"release_command": "bad\u{0}command"}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.text());
    let res = t
        .patch(
            &format!("/api/v1/apps/{app}"),
            json!({"release_command": "  npm run migrate  "}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["release_command"], "npm run migrate");

    // Runs before the candidate starts, with the deployment's own container config.
    let first = deploy(&t, &auth, &app).await;
    assert_eq!(first["status"], "healthy");
    let first_id = first["id"].as_str().unwrap().to_string();
    assert_eq!(
        t.fake.releases.lock().unwrap().clone(),
        vec![(first_id.clone(), "npm run migrate".to_string())]
    );
    let log = t
        .get(&format!("/api/v1/deployments/{first_id}/log"), Some(&auth))
        .await
        .text();
    assert!(log.contains("fake release npm run migrate"), "{log}");

    // A failing release fails the deployment before any container starts.
    t.fake
        .release_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let started = t.fake.started().len();
    let failed = deploy(&t, &auth, &app).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(t.fake.started().len(), started, "no candidate started");
    let detail = t
        .get(&format!("/api/v1/apps/{app}"), Some(&auth))
        .await
        .json();
    assert_eq!(detail["active_deployment_id"], first_id.as_str());
    assert_eq!(detail["status"], "running");
    t.fake
        .release_fails
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // Rollbacks reuse an image whose release already ran.
    let second = deploy(&t, &auth, &app).await;
    let releases = t.fake.releases.lock().unwrap().len();
    let res = t
        .post(
            &format!("/api/v1/deployments/{first_id}/rollback"),
            json!({}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let rb_id = res.json()["deployment_id"].as_str().unwrap().to_string();
    assert_eq!(t.wait_deployment(&rb_id, &auth).await["status"], "healthy");
    assert_eq!(t.fake.releases.lock().unwrap().len(), releases);
    assert_ne!(second["id"], rb_id.as_str());

    // Blank clears it; no redeploy needed since it only affects the next version.
    let res = t
        .patch(
            &format!("/api/v1/apps/{app}"),
            json!({"release_command": ""}),
            &auth,
        )
        .await;
    assert_eq!(res.json()["release_command"], Value::Null);
    assert_eq!(res.json()["redeploy_required"], false);
    deploy(&t, &auth, &app).await;
    assert_eq!(t.fake.releases.lock().unwrap().len(), releases);
}

#[tokio::test]
async fn failed_deploys_are_notified() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (url, received) = notification_sink().await;
    t.post(
        "/api/v1/notifications",
        json!({"kind": "generic", "url": url}),
        Some(&auth),
    )
    .await;
    let app_id = git_app(&t, &auth).await;

    // A first deploy that fails leaves nothing serving.
    t.fake.set_unhealthy(true);
    assert_eq!(deploy(&t, &auth, &app_id).await["status"], "failed");
    let events = wait_for(&received, 1).await;
    assert_eq!(events[0]["event"], "deploy.failed");
    assert_eq!(events[0]["app"], "api");
    assert_eq!(events[0]["from"], "abc123");
    assert_eq!(events[0]["to"], "failed");
    let message = events[0]["message"].as_str().unwrap();
    assert!(
        message.contains("deploy of app `api` (abc123) failed"),
        "{message}"
    );
    assert!(!message.contains("still serving"), "{message}");

    // A healthy deploy sends nothing; a later failure says the old version still serves.
    t.fake.set_unhealthy(false);
    assert_eq!(deploy(&t, &auth, &app_id).await["status"], "healthy");
    t.fake.set_unhealthy(true);
    assert_eq!(deploy(&t, &auth, &app_id).await["status"], "failed");
    let events = wait_for(&received, 2).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1]["event"], "deploy.failed");
    assert_eq!(events[1]["to"], "running");
    assert!(
        events[1]["detail"]
            .as_str()
            .unwrap()
            .ends_with("; the previous version is still serving")
    );
}

/// A git app with previews to exercise, and its webhook secret.
async fn previewed_app(t: &TestApp, auth: &str, name: &str) -> (String, String) {
    let pid = project(t, auth).await;
    let res = t
        .post(
            "/api/v1/apps",
            json!({
                "project_id": pid, "name": name, "deploy_type": "git",
                "git_repo_url": "https://github.com/acme/web.git", "git_branch": "main",
                "git_credential": "ghp_token", "container_port": 3000,
                "volumes": [{"name": "data", "mount_path": "/data"}],
            }),
            Some(auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let id = res.json()["id"].as_str().unwrap().to_string();
    let secret = t
        .get(&format!("/api/v1/apps/{id}/webhook"), Some(auth))
        .await
        .json()["secret"]
        .as_str()
        .unwrap()
        .to_string();
    (id, secret)
}

fn github_pr(action: &str, number: i64, head_repo: &str) -> String {
    json!({
        "action": action,
        "number": number,
        "pull_request": {
            "head": { "ref": "feature", "repo": { "full_name": head_repo } },
            "base": { "ref": "main", "repo": { "full_name": "acme/web" } },
        },
    })
    .to_string()
}

async fn github_event(t: &TestApp, app_id: &str, secret: &str, body: &str) -> Resp {
    let signature = sign(secret, body);
    webhook(
        t,
        app_id,
        &[
            ("x-github-event", "pull_request"),
            ("x-hub-signature-256", &signature),
        ],
        body,
    )
    .await
}

/// Waits for a preview deleted in the background.
async fn wait_gone(t: &TestApp, auth: &str, app_id: &str) {
    for _ in 0..200 {
        let res = t.get(&format!("/api/v1/apps/{app_id}"), Some(auth)).await;
        if res.status == StatusCode::NOT_FOUND {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{app_id} was not deleted");
}

#[tokio::test]
async fn pull_requests_get_preview_environments() {
    let t = test_app().await;
    let auth = t.admin().await;
    let res = t
        .patch(
            "/api/v1/settings",
            json!({"root_domain": "apps.test"}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let (app_id, secret) = previewed_app(&t, &auth, "web").await;
    let app_url = format!("/api/v1/apps/{app_id}");
    let res = t
        .patch(
            &app_url,
            json!({"env": {"PROD_ONLY": {"value": "prod"}}}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());

    // Preview variables: secrets are write-only, like the app's own.
    let res = t
        .patch(
            &format!("{app_url}/preview-env"),
            json!({
                "DATABASE_URL": {"value": "postgres://preview"},
                "MODE": {"value": "preview", "is_secret": false, "build": true},
            }),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let template = t
        .get(&format!("{app_url}/preview-env"), Some(&auth))
        .await
        .json();
    assert_eq!(
        template,
        json!([
            {"key": "DATABASE_URL", "value": null, "is_secret": true, "build": false},
            {"key": "MODE", "value": "preview", "is_secret": false, "build": true},
        ])
    );

    // Off by default, and never for forks.
    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert!(res.json()["ignored"].is_string());
    let res = t
        .patch(&app_url, json!({"previews_enabled": true}), &auth)
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["previews_enabled"], true);
    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 7, "fork/web")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let res = github_event(&t, &app_id, &secret, &github_pr("labeled", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let bad = github_pr("opened", 7, "acme/web");
    let res = webhook(
        &t,
        &app_id,
        &[
            ("x-github-event", "pull_request"),
            ("x-hub-signature-256", &sign("wrong", &bad)),
        ],
        &bad,
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert!(
        t.get("/api/v1/apps", Some(&auth)).await.json()[1].is_null(),
        "no preview yet"
    );

    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let preview_id = res.json()["preview_id"].as_str().unwrap().to_string();
    let dep = res.json()["deployment_id"].as_str().unwrap().to_string();
    assert_eq!(t.wait_deployment(&dep, &auth).await["status"], "healthy");

    let preview_url = format!("/api/v1/apps/{preview_id}");
    let preview = t.get(&preview_url, Some(&auth)).await.json();
    assert_eq!(preview["name"], "web-pr-7");
    assert_eq!(preview["preview_of"], app_id.as_str());
    assert_eq!(preview["pr_number"], 7);
    assert_eq!(preview["git_branch"], "feature");
    assert_eq!(preview["container_port"], 3000);
    assert_eq!(
        preview["env"],
        json!([
            {"key": "DATABASE_URL", "value": null, "is_secret": true, "build": false},
            {"key": "MODE", "value": "preview", "is_secret": false, "build": true},
        ]),
        "preview variables, never the app's own"
    );
    assert_eq!(preview["volumes"][0]["mount_path"], "/data");
    let spec = t
        .fake
        .started()
        .into_iter()
        .find(|s| s.deployment_id == dep)
        .unwrap();
    assert_eq!(spec.env["DATABASE_URL"], "postgres://preview");
    assert!(!spec.env.contains_key("PROD_ONLY"));
    // Volumes are named after the preview, so it starts with empty ones.
    assert_eq!(spec.resource_name, "web-pr-7");
    assert_eq!(spec.volumes[0].mount_path, "/data");
    let build = t.fake.builds.lock().unwrap().last().cloned().unwrap();
    match build {
        BuildSpec::Git {
            branch,
            credential,
            build_env,
            ..
        } => {
            assert_eq!(branch, "feature");
            assert_eq!(credential.as_deref(), Some("ghp_token"));
            assert_eq!(build_env.get("MODE").map(String::as_str), Some("preview"));
        }
        other => panic!("unexpected build {other:?}"),
    }

    // The preview is behind the app's password, and follows its changes.
    let route = |t: &TestApp| {
        t.fake
            .proxy()
            .routes
            .into_iter()
            .find(|r| r.hostnames == ["web-pr-7.apps.test"])
            .expect("preview route")
    };
    assert_eq!(route(&t).basic_auth, None);
    let res = t
        .patch(
            &app_url,
            json!({"basic_auth": {"username": "admin", "password": "correct horse"}}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(route(&t).basic_auth.unwrap().username, "admin");
    let res = t.patch(&app_url, json!({"basic_auth": null}), &auth).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(route(&t).basic_auth, None);

    // The pull request owns the preview's name, branch and password.
    for body in [
        json!({"name": "other"}),
        json!({"git_branch": "main"}),
        json!({"previews_enabled": true}),
        json!({"max_previews": 5}),
        json!({"basic_auth": {"username": "a", "password": "correct horse"}}),
    ] {
        let res = t.patch(&preview_url, body.clone(), &auth).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(
        t.get(&format!("{preview_url}/webhook"), Some(&auth))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        t.get(&format!("{preview_url}/preview-env"), Some(&auth))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );

    // New commits redeploy the same preview.
    let res = github_event(
        &t,
        &app_id,
        &secret,
        &github_pr("synchronize", 7, "acme/web"),
    )
    .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    assert_eq!(res.json()["preview_id"], preview_id.as_str());
    let dep2 = res.json()["deployment_id"].as_str().unwrap().to_string();
    assert_ne!(dep2, dep);
    assert_eq!(t.wait_deployment(&dep2, &auth).await["status"], "healthy");

    let names = |list: Value| -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        names(t.get("/api/v1/apps", Some(&auth)).await.json()),
        ["web", "web-pr-7"]
    );
    assert_eq!(
        names(
            t.get("/api/v1/apps?previews=false", Some(&auth))
                .await
                .json()
        ),
        ["web"]
    );
    assert_eq!(
        names(
            t.get(&format!("/api/v1/apps?preview_of={app_id}"), Some(&auth))
                .await
                .json()
        ),
        ["web-pr-7"]
    );

    // Closing the pull request deletes the preview with its container and volumes.
    let res = github_event(&t, &app_id, &secret, &github_pr("closed", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    wait_gone(&t, &auth, &preview_id).await;
    assert!(t.fake.removed().contains(&fake_container_id(&dep2)));
    assert!(
        t.fake
            .removed_volumes
            .lock()
            .unwrap()
            .contains(&"forgenerd-web-pr-7-data".to_string())
    );
    assert!(
        t.fake
            .proxy()
            .routes
            .iter()
            .all(|r| r.hostnames != ["web-pr-7.apps.test"])
    );
    assert_eq!(t.get(&app_url, Some(&auth)).await.status, StatusCode::OK);
}

#[tokio::test]
async fn previews_from_gitlab_and_gitea_are_limited_and_go_with_their_app() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (app_id, secret) = previewed_app(&t, &auth, "shop").await;
    let res = t
        .patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"previews_enabled": true}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());

    let gitlab = |action: &str, iid: i64, oldrev: Option<&str>| {
        let mut attrs = json!({
            "iid": iid, "action": action, "source_branch": format!("mr-{iid}"),
            "source_project_id": 5, "target_project_id": 5,
        });
        if let Some(rev) = oldrev {
            attrs["oldrev"] = json!(rev);
        }
        json!({"object_kind": "merge_request", "object_attributes": attrs}).to_string()
    };
    let send = |body: String| {
        let t = &t;
        let app_id = &app_id;
        let secret = &secret;
        async move {
            webhook(
                t,
                app_id,
                &[
                    ("x-gitlab-event", "Merge Request Hook"),
                    ("x-gitlab-token", secret),
                ],
                &body,
            )
            .await
        }
    };

    let mut previews = Vec::new();
    for iid in 1..=3 {
        let res = send(gitlab("open", iid, None)).await;
        assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
        previews.push(res.json()["preview_id"].as_str().unwrap().to_string());
        let dep = res.json()["deployment_id"].as_str().unwrap().to_string();
        t.wait_deployment(&dep, &auth).await;
    }
    let res = send(gitlab("open", 4, None)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["ignored"], "preview limit reached");
    // The limit is per app.
    for max in [0, 21] {
        let res = t
            .patch(
                &format!("/api/v1/apps/{app_id}"),
                json!({"max_previews": max}),
                &auth,
            )
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{max}");
    }
    let res = t
        .patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"max_previews": 4}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["max_previews"], 4);
    let res = send(gitlab("open", 4, None)).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
        .await;
    // Title and label edits do not redeploy; new commits do.
    let before = t.deployment_ids(&previews[0]).await.len();
    let res = send(gitlab("update", 1, None)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(t.deployment_ids(&previews[0]).await.len(), before);
    let res = send(gitlab("update", 1, Some("abc123"))).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
        .await;

    // Merging deletes the preview and frees its slot.
    let res = send(gitlab("merge", 1, None)).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    wait_gone(&t, &auth, &previews[0]).await;

    // Gitea signs the body without the `sha256=` prefix and says `synchronized`.
    let body = json!({
        "action": "synchronized",
        "number": 5,
        "pull_request": {
            "head": { "ref": "gitea-branch", "repo": { "full_name": "acme/web" } },
            "base": { "ref": "main", "repo": { "full_name": "acme/web" } },
        },
    })
    .to_string();
    let signature = sign(&secret, &body);
    let res = webhook(
        &t,
        &app_id,
        &[
            ("x-gitea-event", "pull_request"),
            ("x-gitea-signature", signature.trim_start_matches("sha256=")),
        ],
        &body,
    )
    .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let gitea_preview = res.json()["preview_id"].as_str().unwrap().to_string();
    t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
        .await;
    assert_eq!(
        t.get(&format!("/api/v1/apps/{gitea_preview}"), Some(&auth))
            .await
            .json()["git_branch"],
        "gitea-branch"
    );

    // Deleting the app deletes its previews first, with their volumes.
    let res = t.delete(&format!("/api/v1/apps/{app_id}"), &auth).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.text());
    assert!(t.get("/api/v1/apps", Some(&auth)).await.json()[0].is_null());
    let removed = t.fake.removed_volumes.lock().unwrap().clone();
    for name in ["shop-pr-2", "shop-pr-3", "shop-pr-4", "shop-pr-5"] {
        assert!(
            removed.contains(&format!("forgenerd-{name}-data")),
            "{name}: {removed:?}"
        );
    }
}

#[tokio::test]
async fn previews_need_a_git_app() {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = project(&t, &auth).await;
    let res = t
        .post(
            "/api/v1/apps",
            json!({"project_id": pid, "name": "img", "deploy_type": "image", "image_name": "nginx"}),
            Some(&auth),
        )
        .await;
    let id = res.json()["id"].as_str().unwrap().to_string();
    for body in [
        json!({"previews_enabled": true}),
        json!({"max_previews": 5}),
    ] {
        let res = t
            .patch(&format!("/api/v1/apps/{id}"), body.clone(), &auth)
            .await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(
        t.get(&format!("/api/v1/apps/{id}/preview-env"), Some(&auth))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn simultaneous_pull_requests_respect_the_preview_limit() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (app_id, secret) = previewed_app(&t, &auth, "burst").await;
    let res = t
        .patch(
            &format!("/api/v1/apps/{app_id}"),
            json!({"previews_enabled": true, "max_previews": 2}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());

    let open = |n: i64| {
        let t = &t;
        let app_id = &app_id;
        let secret = &secret;
        async move { github_event(t, app_id, secret, &github_pr("opened", n, "acme/web")).await }
    };
    // Five new pull requests at once, plus the same one delivered twice.
    let results = tokio::join!(open(1), open(2), open(3), open(4), open(5), open(1));
    let results = [
        results.0, results.1, results.2, results.3, results.4, results.5,
    ];
    let accepted = results
        .iter()
        .filter(|r| r.status == StatusCode::ACCEPTED)
        .count();
    assert!(
        results
            .iter()
            .all(|r| r.status == StatusCode::ACCEPTED || r.status == StatusCode::OK),
        "{:?}",
        results.iter().map(Resp::text).collect::<Vec<_>>()
    );
    let previews = t
        .get(&format!("/api/v1/apps?preview_of={app_id}"), Some(&auth))
        .await
        .json();
    assert_eq!(previews.as_array().unwrap().len(), 2, "{previews}");
    assert!(accepted >= 2);
}

#[tokio::test]
async fn previews_that_cannot_be_checked_are_deleted_when_idle() {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = project(&t, &auth).await;
    // Nothing listens there, so the git host can't be asked about the pull requests.
    let res = t
        .post(
            "/api/v1/apps",
            json!({
                "project_id": pid, "name": "quiet", "deploy_type": "git",
                "git_repo_url": "https://127.0.0.1:9/acme/web.git", "git_branch": "main",
                "volumes": [{"name": "data", "mount_path": "/data"}],
            }),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let app_id = res.json()["id"].as_str().unwrap().to_string();
    let secret = t
        .get(&format!("/api/v1/apps/{app_id}/webhook"), Some(&auth))
        .await
        .json()["secret"]
        .as_str()
        .unwrap()
        .to_string();
    t.patch(
        &format!("/api/v1/apps/{app_id}"),
        json!({"previews_enabled": true}),
        &auth,
    )
    .await;

    let mut previews = Vec::new();
    for n in [1, 2] {
        let body = github_pr("opened", n, "acme/web");
        let signature = sign(&secret, &body);
        let res = webhook(
            &t,
            &app_id,
            &[
                ("x-gitea-event", "pull_request"),
                ("x-github-event", "pull_request"),
                ("x-gitea-signature", signature.trim_start_matches("sha256=")),
            ],
            &body,
        )
        .await;
        assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
        t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
            .await;
        previews.push(res.json()["preview_id"].as_str().unwrap().to_string());
    }
    let host: Option<String> = sqlx::query_scalar("SELECT pr_host FROM apps WHERE id = ?")
        .bind(&previews[0])
        .fetch_one(&t.state.db)
        .await
        .unwrap();
    assert_eq!(host.as_deref(), Some("gitea"));

    // Recently deployed previews stay, whatever the host says.
    assert_eq!(forgenerd::api::previews::sweep(&t.state).await.unwrap(), 0);

    // PR 1's preview was last deployed longer ago than the idle window.
    let ago = format!("-{} days", forgenerd::api::previews::IDLE_DAYS + 1);
    for query in [
        "UPDATE deployments SET started_at = datetime('now', ?) WHERE app_id = ?",
        "UPDATE apps SET created_at = datetime('now', ?) WHERE id = ?",
    ] {
        sqlx::query(query)
            .bind(&ago)
            .bind(&previews[0])
            .execute(&t.state.db)
            .await
            .unwrap();
    }
    assert_eq!(forgenerd::api::previews::sweep(&t.state).await.unwrap(), 1);
    assert_eq!(
        t.get(&format!("/api/v1/apps/{}", previews[0]), Some(&auth))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert!(
        t.fake
            .removed_volumes
            .lock()
            .unwrap()
            .contains(&"forgenerd-quiet-pr-1-data".to_string())
    );
    assert_eq!(
        t.get(&format!("/api/v1/apps/{}", previews[1]), Some(&auth))
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn previews_need_an_access_token_rather_than_a_deploy_key() {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = project(&t, &auth).await;
    let key =
        "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaA==\n-----END OPENSSH PRIVATE KEY-----\n";
    let res = t
        .post(
            "/api/v1/apps",
            json!({
                "project_id": pid, "name": "private", "deploy_type": "git",
                "git_repo_url": "git@github.com:acme/private.git", "git_credential": key,
            }),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    assert_eq!(res.json()["previews_enabled"], false, "previews start off");
    let id = res.json()["id"].as_str().unwrap().to_string();
    let url = format!("/api/v1/apps/{id}");

    let res = t
        .patch(&url, json!({"previews_enabled": true}), &auth)
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.text());
    assert!(res.text().contains("access token"), "{}", res.text());

    // Replacing the key with a token in the same change is allowed.
    let res = t
        .patch(
            &url,
            json!({"previews_enabled": true, "git_credential": "github_pat_123"}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());

    // While previews are on, a deploy key can't come back by either route.
    let res = t.patch(&url, json!({"git_credential": key}), &auth).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.text());
    let res = t
        .post(
            &format!("{url}/deployment"),
            json!({
                "deploy_type": "git", "git_repo_url": "git@github.com:acme/private.git",
                "git_credential": key,
            }),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", res.text());
    // Saving the method again without a new credential keeps the token.
    let res = t
        .post(
            &format!("{url}/deployment"),
            json!({"deploy_type": "git", "git_repo_url": "https://github.com/acme/private.git"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());

    // With previews off, the key is accepted again.
    let res = t
        .patch(
            &url,
            json!({"previews_enabled": false, "git_credential": key}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
}

/// Waits until `check` holds, polling the API.
async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn reopening_while_the_preview_is_deleted_makes_a_new_one() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (app_id, secret) = previewed_app(&t, &auth, "flip").await;
    t.patch(
        &format!("/api/v1/apps/{app_id}"),
        json!({"previews_enabled": true}),
        &auth,
    )
    .await;

    // A build of the preview is running, so deleting it has to wait.
    let hold = t.fake.hold_builds.lock().await;
    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let old = res.json()["preview_id"].as_str().unwrap().to_string();
    let dep = res.json()["deployment_id"].as_str().unwrap().to_string();
    eventually("the build to start", || async {
        t.get(&format!("/api/v1/deployments/{dep}"), Some(&auth))
            .await
            .json()["status"]
            == "building"
    })
    .await;

    let res = github_event(&t, &app_id, &secret, &github_pr("closed", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    // Answered at once, without waiting for the build or the deletion.
    let res = github_event(&t, &app_id, &secret, &github_pr("reopened", 7, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    assert_eq!(res.json()["pending"], 7);
    drop(hold);

    // The old preview goes, then a new one is made for the reopened pull request.
    wait_gone(&t, &auth, &old).await;
    let url = format!("/api/v1/apps?preview_of={app_id}");
    eventually("the new preview", || async {
        let list = t.get(&url, Some(&auth)).await.json();
        list[0]["pr_number"] == 7 && list[0]["last_deployment"]["status"] == "healthy"
    })
    .await;
    let list = t.get(&url, Some(&auth)).await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_ne!(list[0]["id"], old.as_str());
}

#[tokio::test]
async fn preview_names_fit_and_avoid_taken_names() {
    let t = test_app().await;
    let auth = t.admin().await;
    let long = "a".repeat(60);
    let (app_id, secret) = previewed_app(&t, &auth, &long).await;
    t.patch(
        &format!("/api/v1/apps/{app_id}"),
        json!({"previews_enabled": true, "max_previews": 3}),
        &auth,
    )
    .await;
    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 12, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let preview = res.json()["preview_id"].as_str().unwrap().to_string();
    let name = t
        .get(&format!("/api/v1/apps/{preview}"), Some(&auth))
        .await
        .json()["name"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(name, format!("{}-pr-12", "a".repeat(57)));

    // Another app already has the name a preview would get.
    let (web_id, web_secret) = previewed_app(&t, &auth, "web").await;
    let pid = project(&t, &auth).await;
    let res = t
        .post(
            "/api/v1/apps",
            json!({"project_id": pid, "name": "web-pr-3", "deploy_type": "image", "image_name": "nginx"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    t.patch(
        &format!("/api/v1/apps/{web_id}"),
        json!({"previews_enabled": true}),
        &auth,
    )
    .await;
    let res = github_event(
        &t,
        &web_id,
        &web_secret,
        &github_pr("opened", 3, "acme/web"),
    )
    .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let preview = res.json()["preview_id"].as_str().unwrap().to_string();
    let name = t
        .get(&format!("/api/v1/apps/{preview}"), Some(&auth))
        .await
        .json()["name"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        name.starts_with("web-pr-3-") && name.len() == "web-pr-3-".len() + 4,
        "{name}"
    );
}

#[tokio::test]
async fn previews_turned_off_keep_following_their_pull_requests() {
    let t = test_app().await;
    let auth = t.admin().await;
    let (app_id, secret) = previewed_app(&t, &auth, "off").await;
    let app_url = format!("/api/v1/apps/{app_id}");
    t.patch(&app_url, json!({"previews_enabled": true}), &auth)
        .await;
    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 1, "acme/web")).await;
    let preview = res.json()["preview_id"].as_str().unwrap().to_string();
    t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
        .await;
    t.patch(&app_url, json!({"previews_enabled": false}), &auth)
        .await;

    // New commits still redeploy the existing preview...
    let res = github_event(
        &t,
        &app_id,
        &secret,
        &github_pr("synchronize", 1, "acme/web"),
    )
    .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    assert_eq!(res.json()["preview_id"], preview.as_str());
    t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
        .await;
    // ...but new pull requests get none.
    let res = github_event(&t, &app_id, &secret, &github_pr("opened", 2, "acme/web")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["ignored"], "previews are off for this app");

    // Closing a pull request without a preview says so.
    let res = github_event(&t, &app_id, &secret, &github_pr("closed", 2, "acme/web")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["ignored"], "this pull request has no preview");
    let res = github_event(&t, &app_id, &secret, &github_pr("closed", 1, "acme/web")).await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    wait_gone(&t, &auth, &preview).await;
}
