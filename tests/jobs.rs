mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use forgenerd::jobs;

struct Fixture {
    t: TestApp,
    auth: String,
    pid: String,
    app: String,
}

async fn fixture() -> Fixture {
    let t = test_app().await;
    let auth = t.admin().await;
    let pid = t
        .post("/api/v1/projects", json!({"name": "p"}), Some(&auth))
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let app = t
        .post(
            "/api/v1/apps",
            json!({"project_id": pid, "name": "web", "image_name": "nginx", "container_port": 80}),
            Some(&auth),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let res = t
        .patch(
            &format!("/api/v1/apps/{app}"),
            json!({"env": {"GREETING": {"value": "hi"}}, "volumes": [{"name": "data", "mount_path": "/data"}]}),
            &auth,
        )
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    Fixture { t, auth, pid, app }
}

async fn deploy(f: &Fixture) -> String {
    let dep =
        f.t.post(
            &format!("/api/v1/apps/{}/deploy", f.app),
            json!({}),
            Some(&f.auth),
        )
        .await
        .json()["deployment_id"]
            .as_str()
            .unwrap()
            .to_string();
    f.t.wait_deployment(&dep, &f.auth).await;
    dep
}

async fn create(f: &Fixture, command: &str, cron: &str) -> String {
    let res =
        f.t.post(
            "/api/v1/jobs",
            json!({"app_id": f.app, "command": command, "cron_expr": cron}),
            Some(&f.auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    res.json()["id"].as_str().unwrap().to_string()
}

async fn wait_run(t: &TestApp, auth: &str, job: &str) -> Value {
    for _ in 0..200 {
        let runs = t
            .get(&format!("/api/v1/jobs/{job}/runs"), Some(auth))
            .await
            .json();
        if let Some(run) = runs.get(0)
            && run["status"] != "running"
        {
            return run.clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job run did not finish");
}

#[tokio::test]
async fn jobs_validate_and_list_per_app() {
    let f = fixture().await;
    let (t, auth) = (&f.t, &f.auth);
    let stack = "services:\n  a:\n    image: x\n";
    let compose = t
        .post(
            "/api/v1/apps",
            json!({"project_id": f.pid, "name": "stack", "deploy_type": "compose", "compose_yaml": stack}),
            Some(auth),
        )
        .await;
    let compose = compose.json()["id"].as_str().unwrap().to_string();
    for (body, why) in [
        (
            json!({"app_id": f.app, "command": "  ", "cron_expr": "0 * * * *"}),
            "empty command",
        ),
        (
            json!({"app_id": f.app, "command": "a\u{0}b", "cron_expr": "0 * * * *"}),
            "NUL",
        ),
        (
            json!({"app_id": f.app, "command": "true", "cron_expr": "0 * * *"}),
            "4 fields",
        ),
        (
            json!({"app_id": "nope", "command": "true", "cron_expr": "0 * * * *"}),
            "no app",
        ),
        (
            json!({"app_id": compose, "command": "true", "cron_expr": "0 * * * *"}),
            "compose",
        ),
    ] {
        assert_eq!(
            t.post("/api/v1/jobs", body, Some(auth)).await.status,
            StatusCode::BAD_REQUEST,
            "{why}"
        );
    }

    let job = create(&f, " npm run cleanup ", "0 3 * * *").await;
    let list = t
        .get(&format!("/api/v1/jobs?app_id={}", f.app), Some(auth))
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["command"], "npm run cleanup");
    assert!(list[0]["next_run_at"].is_string());
    assert_eq!(list[0]["last_run"], Value::Null);
    let other = t
        .get(&format!("/api/v1/jobs?app_id={compose}"), Some(auth))
        .await
        .json();
    assert!(other.as_array().unwrap().is_empty());

    let paused = t
        .patch(
            &format!("/api/v1/jobs/{job}"),
            json!({"enabled": false, "command": "true"}),
            auth,
        )
        .await
        .json();
    assert_eq!(paused["enabled"], false);
    assert_eq!(paused["command"], "true");
    assert_eq!(paused["next_run_at"], Value::Null);

    // Deleting the app removes its jobs.
    t.delete(&format!("/api/v1/apps/{}", f.app), auth).await;
    assert_eq!(
        t.get(&format!("/api/v1/jobs/{job}"), Some(auth))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn runs_use_the_active_image_env_and_volumes() {
    let f = fixture().await;
    let (t, auth) = (&f.t, &f.auth);
    let job = create(&f, "echo $GREETING", "0 3 * * *").await;

    // Not deployed yet: the run fails with a clear reason.
    t.post(&format!("/api/v1/jobs/{job}/run"), json!({}), Some(auth))
        .await;
    let run = wait_run(t, auth, &job).await;
    assert_eq!(run["status"], "failed");
    assert!(run["error"].as_str().unwrap().contains("not been deployed"));

    deploy(&f).await;
    t.fake.releases.lock().unwrap().clear();
    let res = t
        .post(&format!("/api/v1/jobs/{job}/run"), json!({}), Some(auth))
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED);
    let run_id = res.json()["run_id"].as_str().unwrap().to_string();
    let run = wait_run(t, auth, &job).await;
    assert_eq!(run["id"], run_id.as_str());
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(run["trigger"], "manual");
    assert_eq!(run["output"], "fake release echo $GREETING");

    // The one-off container is labelled with the run, not the active deployment, so
    // startup cleanup never mistakes it for the app's container.
    let releases = t.fake.releases.lock().unwrap().clone();
    assert_eq!(releases, vec![(run_id, "echo $GREETING".to_string())]);
    let spec = t
        .fake
        .command_specs
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert_eq!(spec.image, "nginx");
    assert_eq!(spec.env.get("GREETING").map(String::as_str), Some("hi"));
    assert_eq!(spec.volumes[0].mount_path, "/data");

    t.fake.release_fails.store(true, Ordering::SeqCst);
    t.post(&format!("/api/v1/jobs/{job}/run"), json!({}), Some(auth))
        .await;
    let run = wait_run(t, auth, &job).await;
    assert_eq!(run["status"], "failed");
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .contains("exited with code 1")
    );
    let detail = t
        .get(&format!("/api/v1/jobs/{job}"), Some(auth))
        .await
        .json();
    assert_eq!(detail["last_run"]["status"], "failed");
}

#[tokio::test]
async fn scheduler_skips_paused_jobs_and_stopped_apps() {
    use chrono::TimeZone;
    let f = fixture().await;
    let (t, auth) = (&f.t, &f.auth);
    let nightly = create(&f, "true", "30 2 * * *").await;
    let hourly = create(&f, "true", "0 * * * *").await;
    let at = |h, m, s| chrono::Utc.with_ymd_and_hms(2026, 11, 24, h, m, s).unwrap();

    // Never deployed: nothing is due.
    assert!(
        jobs::due_jobs(&t.state, at(2, 30, 0))
            .await
            .unwrap()
            .is_empty()
    );

    deploy(&f).await;
    assert_eq!(
        jobs::due_jobs(&t.state, at(2, 30, 7)).await.unwrap(),
        vec![nightly.clone()]
    );
    assert_eq!(
        jobs::due_jobs(&t.state, at(3, 0, 0)).await.unwrap(),
        vec![hourly.clone()]
    );
    assert!(
        jobs::due_jobs(&t.state, at(2, 31, 0))
            .await
            .unwrap()
            .is_empty()
    );

    t.patch(
        &format!("/api/v1/jobs/{nightly}"),
        json!({"enabled": false}),
        auth,
    )
    .await;
    assert!(
        jobs::due_jobs(&t.state, at(2, 30, 0))
            .await
            .unwrap()
            .is_empty()
    );

    t.post(
        &format!("/api/v1/apps/{}/stop", f.app),
        json!({}),
        Some(auth),
    )
    .await;
    assert!(
        jobs::due_jobs(&t.state, at(3, 0, 0))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn failed_runs_are_notified() {
    let f = fixture().await;
    let (t, auth) = (&f.t, &f.auth);

    let received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let store = received.clone();
    let sink = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let store = store.clone();
            async move {
                store.lock().unwrap().push(body);
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, sink).await.unwrap() });
    t.post(
        "/api/v1/notifications",
        json!({"kind": "generic", "url": url}),
        Some(auth),
    )
    .await;

    deploy(&f).await;
    t.fake.release_fails.store(true, Ordering::SeqCst);
    let job = create(&f, "./bin/digest", "0 * * * *").await;
    t.post(&format!("/api/v1/jobs/{job}/run"), json!({}), Some(auth))
        .await;
    assert_eq!(wait_run(t, auth, &job).await["status"], "failed");

    for _ in 0..200 {
        if !received.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let events = received.lock().unwrap().clone();
    assert_eq!(events[0]["event"], "job.failed");
    assert!(
        events[0]["message"]
            .as_str()
            .unwrap()
            .contains("scheduled job `./bin/digest` of app `web` failed")
    );
}

async fn wait_command(t: &TestApp, auth: &str, id: &str) -> Value {
    for _ in 0..200 {
        let run = t
            .get(&format!("/api/v1/commands/{id}"), Some(auth))
            .await
            .json();
        if run["status"] != "running" {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("command did not finish");
}

#[tokio::test]
async fn one_off_commands_run_in_the_active_image() {
    let f = fixture().await;
    let (t, auth) = (&f.t, &f.auth);
    let stack = "services:\n  a:\n    image: x\n";
    let compose = t
        .post(
            "/api/v1/apps",
            json!({"project_id": f.pid, "name": "stack", "deploy_type": "compose", "compose_yaml": stack}),
            Some(auth),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    for (body, status, why) in [
        (
            json!({"app_id": f.app, "command": " "}),
            StatusCode::BAD_REQUEST,
            "empty",
        ),
        (
            json!({"app_id": f.app, "command": "a\u{0}b"}),
            StatusCode::BAD_REQUEST,
            "NUL",
        ),
        (
            json!({"app_id": "nope", "command": "true"}),
            StatusCode::BAD_REQUEST,
            "no app",
        ),
        (
            json!({"app_id": compose, "command": "true"}),
            StatusCode::BAD_REQUEST,
            "compose",
        ),
        // Refused up front rather than recorded as a failed run.
        (
            json!({"app_id": f.app, "command": "true"}),
            StatusCode::CONFLICT,
            "not deployed",
        ),
    ] {
        let res = t.post("/api/v1/commands", body, Some(auth)).await;
        assert_eq!(res.status, status, "{why}: {}", res.text());
    }
    assert_eq!(
        t.post(
            "/api/v1/commands",
            json!({"app_id": f.app, "command": "true"}),
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );

    deploy(&f).await;
    t.fake.releases.lock().unwrap().clear();
    let res = t
        .post(
            "/api/v1/commands",
            json!({"app_id": f.app, "command": " rails db:seed "}),
            Some(auth),
        )
        .await;
    assert_eq!(res.status, StatusCode::ACCEPTED, "{}", res.text());
    let id = res.json()["id"].as_str().unwrap().to_string();
    let run = wait_command(t, auth, &id).await;
    assert_eq!(run["status"], "succeeded", "{run}");
    assert_eq!(run["command"], "rails db:seed");
    assert_eq!(run["output"], "fake release rails db:seed");
    assert!(run["finished_at"].is_string());

    // Labelled with the run, with the app's image, env and volumes.
    let releases = t.fake.releases.lock().unwrap().clone();
    assert_eq!(releases, vec![(id.clone(), "rails db:seed".to_string())]);
    let spec = t
        .fake
        .command_specs
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert_eq!(spec.image, "nginx");
    assert_eq!(spec.env.get("GREETING").map(String::as_str), Some("hi"));
    assert_eq!(spec.volumes[0].mount_path, "/data");

    t.fake.release_fails.store(true, Ordering::SeqCst);
    let failed = t
        .post(
            "/api/v1/commands",
            json!({"app_id": f.app, "command": "false"}),
            Some(auth),
        )
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let run = wait_command(t, auth, &failed).await;
    assert_eq!(run["status"], "failed");
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .contains("exited with code 1")
    );

    let list = t
        .get(&format!("/api/v1/commands?app_id={}", f.app), Some(auth))
        .await
        .json();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![failed.as_str(), id.as_str()]);

    // Deleting the app removes its command history.
    t.delete(&format!("/api/v1/apps/{}", f.app), auth).await;
    assert_eq!(
        t.get(&format!("/api/v1/commands/{id}"), Some(auth))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn interrupted_commands_are_marked_failed() {
    let f = fixture().await;
    sqlx::query(
        "INSERT INTO command_runs (id, app_id, command, status) VALUES ('r1', ?, 'x', 'running')",
    )
    .bind(&f.app)
    .execute(&f.t.state.db)
    .await
    .unwrap();
    assert_eq!(jobs::fail_interrupted(&f.t.state.db).await.unwrap(), 1);
    let run = f.t.get("/api/v1/commands/r1", Some(&f.auth)).await.json();
    assert_eq!(run["status"], "failed");
    assert_eq!(run["error"], "interrupted by a restart");
}
