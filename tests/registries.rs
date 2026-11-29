mod common;

use axum::http::StatusCode;
use serde_json::json;

use common::*;
use forgenerd::executor::BuildSpec;

#[tokio::test]
async fn registry_logins_are_validated_and_never_returned() {
    let t = test_app().await;
    let auth = t.admin().await;

    for (body, why) in [
        (
            json!({"host": "myorg", "username": "u", "password": "p"}),
            "not a registry host",
        ),
        (
            json!({"host": "ghcr.io/org", "username": "u", "password": "p"}),
            "path in host",
        ),
        (
            json!({"host": "ghcr.io", "username": " ", "password": "p"}),
            "blank username",
        ),
        (
            json!({"host": "ghcr.io", "username": "u", "password": ""}),
            "blank password",
        ),
    ] {
        let res = t.post("/api/v1/registries", body, Some(&auth)).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{why}");
    }

    let res = t
        .post(
            "/api/v1/registries",
            json!({"host": "https://GHCR.io/", "username": "bot", "password": "ghp_secret"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    assert!(!res.text().contains("ghp_secret"));
    let created = res.json();
    assert_eq!(created["host"], "ghcr.io");

    let dup = t
        .post(
            "/api/v1/registries",
            json!({"host": "ghcr.io", "username": "x", "password": "y"}),
            Some(&auth),
        )
        .await;
    assert_eq!(dup.status, StatusCode::CONFLICT);

    let list = t.get("/api/v1/registries", Some(&auth)).await;
    assert!(!list.text().contains("ghp_secret"));
    assert_eq!(list.json()[0]["username"], "bot");

    let id = created["id"].as_str().unwrap();
    let path = format!("/api/v1/registries/{id}");
    assert_eq!(t.delete(&path, &auth).await.status, StatusCode::NO_CONTENT);
    assert_eq!(t.delete(&path, &auth).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        t.get("/api/v1/registries", None).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn deployments_pull_with_the_login_for_the_image_registry() {
    let t = test_app().await;
    let auth = t.admin().await;
    for (host, password) in [("ghcr.io", "ghp_secret"), ("docker.io", "hub_secret")] {
        let res = t
            .post(
                "/api/v1/registries",
                json!({"host": host, "username": "bot", "password": password}),
                Some(&auth),
            )
            .await;
        assert_eq!(res.status, StatusCode::CREATED);
    }
    let pid = t
        .post("/api/v1/projects", json!({"name": "p"}), Some(&auth))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();

    for (name, image, expected) in [
        (
            "private",
            "ghcr.io/acme/api:v1",
            Some(("ghcr.io", "ghp_secret")),
        ),
        ("hub", "acme/worker:v1", Some(("docker.io", "hub_secret"))),
        ("public", "quay.io/acme/tool:v1", None),
    ] {
        let res = t
            .post(
                "/api/v1/apps",
                json!({"project_id": pid, "name": name, "image_name": image, "container_port": 80}),
                Some(&auth),
            )
            .await;
        assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
        let app_id = res.json()["id"].as_str().unwrap().to_string();
        let res = t
            .post(
                &format!("/api/v1/apps/{app_id}/deploy"),
                json!({}),
                Some(&auth),
            )
            .await;
        assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
        t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
            .await;

        let builds = t.fake.builds.lock().unwrap().clone();
        let found = builds.iter().find_map(|b| match b {
            BuildSpec::Pull { image: i, auth } if i == image => Some(auth.clone()),
            _ => None,
        });
        let login = found.expect("pulled");
        assert_eq!(
            login.map(|l| (l.host, l.password)),
            expected.map(|(h, p)| (h.to_string(), p.to_string())),
            "{image}"
        );
    }

    // Compose stacks get every login (any service may use a private image).
    let res = t
        .post(
            "/api/v1/apps",
            json!({"project_id": pid, "name": "stack", "deploy_type": "compose",
                   "compose_yaml": "services:\n  web:\n    image: ghcr.io/acme/web:v1\n"}),
            Some(&auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let app_id = res.json()["id"].as_str().unwrap().to_string();
    let res = t
        .post(
            &format!("/api/v1/apps/{app_id}/deploy"),
            json!({}),
            Some(&auth),
        )
        .await;
    t.wait_deployment(res.json()["deployment_id"].as_str().unwrap(), &auth)
        .await;
    let compose = t.fake.composes.lock().unwrap().last().cloned().unwrap();
    let hosts: Vec<_> = compose.registries.iter().map(|l| l.host.as_str()).collect();
    assert_eq!(hosts, ["docker.io", "ghcr.io"]);
}
