//! API des agents (`/api/v1`) : libération d'une tâche, suspension des
//! agents, dépendances.

use super::TestApp;
use crate::workflow::SUSPENDED_MESSAGE;
use axum::http::{Method, StatusCode};
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const PATCH: Method = Method::PATCH;

#[tokio::test]
async fn release_gives_the_task_back() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo'), (1, 'b', 'todo')");
    let claude = t.token(1, "claude", "write");
    let pi = t.token(1, "pi", "write");
    assert_eq!(t.api(POST, "/api/v1/tasks/1/claim", Some(&claude), None).await.status, StatusCode::OK);

    // Un autre agent ne libère pas une tâche détenue.
    let r = t.api(POST, "/api/v1/tasks/1/release", Some(&pi), Some(json!({"status": "todo"}))).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::CONFLICT, "The task is claimed by alice/claude."));
    // Note trop longue : refusée avant toute écriture.
    let long = "x".repeat(crate::review::MAX_LOG_BODY + 1);
    let r = t.api(POST, "/api/v1/tasks/1/release", Some(&claude), Some(json!({"note": long}))).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(t.task_field::<String>(1, "claimed_by"), "alice/claude");
    let r = t.api(POST, "/api/v1/tasks/99/release", Some(&claude), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Sans corps : la prise en charge est rendue, l'état ne change pas.
    let r = t.api(POST, "/api/v1/tasks/1/release", Some(&claude), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let task = r.json();
    assert_eq!((task["status"].as_str(), task["claimed_by"].as_str()), (Some("progress"), None));
    assert_eq!(t.log(1).last().unwrap(), "Released (was claimed by alice/claude)");
    // Tâche abandonnée en cours : un autre agent la reprend, puis la rend en todo avec une note.
    assert_eq!(t.api(POST, "/api/v1/tasks/1/claim", Some(&pi), None).await.status, StatusCode::OK);
    let body = json!({"status": "todo", "note": "BLOCKED: missing credentials"});
    let r = t.api(POST, "/api/v1/tasks/1/release", Some(&pi), Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!((t.status(1), t.task_field::<String>(1, "claimed_by")), ("todo".into(), String::new()));
    let log = t.log(1);
    assert_eq!(log[log.len() - 2..], ["progress → todo", "BLOCKED: missing credentials"]);
    let kind: String = t.conn().query_row("SELECT kind FROM task_log ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(kind, "report");

    // Un agent ne fait pas passer une tâche en revue en todo (décision humaine).
    t.exec("UPDATE tasks SET status = 'review' WHERE id = 2");
    let r = t.api(POST, "/api/v1/tasks/2/release", Some(&claude), Some(json!({"status": "todo"}))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(t.status(2), "review");
}

#[tokio::test]
async fn agents_cannot_release_tasks_of_human_projects() {
    let t = TestApp::new();
    t.exec(&format!(
        "INSERT INTO projects (name, agent) VALUES ('manual', '{}');
         INSERT INTO tasks (user_id, project_id, title, status, claimed_by, claimed_until)
             VALUES (1, 1, 'a', 'progress', 'alice', datetime('now', '+1 hour'));",
        tikedenn_common::NO_AGENT
    ));
    let claude = t.token(1, "claude", "write");
    let r = t.api(POST, "/api/v1/tasks/1/release", Some(&claude), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(t.task_field::<String>(1, "claimed_by"), "alice");
}

#[tokio::test]
async fn suspended_agents_cannot_start_new_tasks() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo'), (1, 'b', 'todo'), (1, 'c', 'deploy')");
    let claude = t.token(1, "claude", "write");
    let s = t.login(1);
    assert_eq!(t.api(POST, "/api/v1/tasks/2/claim", Some(&claude), None).await.status, StatusCode::OK);

    // Suspension depuis le tableau.
    let r = t.form(Some(&s), "/agents/suspend", &[("filter", "0")]).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, "/dashboard?project=0"));

    // Ni changement d'état todo → progress, ni prise en charge, ni claim-next.
    let r = t.api(POST, "/api/v1/tasks/1/move", Some(&claude), Some(json!({"status": "progress"}))).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::CONFLICT, SUSPENDED_MESSAGE));
    let r = t.api(POST, "/api/v1/tasks/1/claim", Some(&claude), None).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::CONFLICT, SUSPENDED_MESSAGE));
    let r = t.api(POST, "/api/v1/tasks/claim-next", Some(&claude), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(r.headers[crate::api::AGENTS_SUSPENDED_HEADER], "1");
    assert_eq!(t.status(1), "todo");

    // Les déploiements continuent (sans l'en-tête de suspension)…
    let r = t.api(POST, "/api/v1/tasks/claim-next", Some(&claude), Some(json!({"status": "deploy"}))).await;
    assert_eq!((r.status, r.json()["id"].as_i64()), (StatusCode::OK, Some(3)));
    let r = t.api(POST, "/api/v1/tasks/claim-next", Some(&claude), Some(json!({"status": "deploy"}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(!r.headers.contains_key(crate::api::AGENTS_SUSPENDED_HEADER));
    // … et la tâche en cours se termine.
    let r = t.api(POST, "/api/v1/tasks/2/move", Some(&claude), Some(json!({"status": "review", "note": "done"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(t.status(2), "review");

    // Reprise depuis le tableau : la tâche todo redevient disponible.
    let r = t.form(Some(&s), "/agents/resume", &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = t.api(POST, "/api/v1/tasks/1/move", Some(&claude), Some(json!({"status": "progress"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(t.task_field::<String>(1, "claimed_by"), "alice/claude");
}

#[tokio::test]
async fn duplicate_dependencies_are_merged() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo'), (1, 'b', 'todo')");
    let claude = t.token(1, "claude", "write");
    let deps_rows = |id: i64| -> i64 {
        t.conn().query_row("SELECT COUNT(*) FROM task_deps WHERE task_id = ?1", [id], |r| r.get(0)).unwrap()
    };

    let body = json!({"title": "c", "depends_on": [2, 1, 2, 1]});
    let r = t.api(POST, "/api/v1/tasks", Some(&claude), Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let task = r.json();
    assert_eq!((task["id"].as_i64(), &task["depends_on"]), (Some(3), &json!([1, 2])));
    assert_eq!(task["status"], "draft");
    assert_eq!(task["blocked_by"], json!([1, 2]));
    assert_eq!(deps_rows(3), 2);
    // Un humain la valide (un agent ne modifie pas un brouillon).
    t.exec("UPDATE tasks SET status = 'todo' WHERE id = 3");

    let r = t.api(PATCH, "/api/v1/tasks/3", Some(&claude), Some(json!({"depends_on": [1, 1]}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["depends_on"], json!([1]));
    assert_eq!(deps_rows(3), 1);
    // Mêmes dépendances, dans le désordre ou en double : rien à journaliser.
    let n = t.log(3).len();
    let r = t.api(PATCH, "/api/v1/tasks/3", Some(&claude), Some(json!({"depends_on": [1, 1, 1]}))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(t.log(3).len(), n);
    let r = t.api(GET, "/api/v1/tasks/3", Some(&claude), None).await;
    assert_eq!(r.json()["depends_on"], json!([1]));

    // Refus : elle-même (même en double), tâche absente, cycle.
    let r = t.api(PATCH, "/api/v1/tasks/3", Some(&claude), Some(json!({"depends_on": [3, 3]}))).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "A task cannot depend on itself."));
    let r = t.api(POST, "/api/v1/tasks", Some(&claude), Some(json!({"title": "d", "depends_on": [9, 9]}))).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "Dependency #9 does not exist."));
    let r = t.api(PATCH, "/api/v1/tasks/1", Some(&claude), Some(json!({"depends_on": [3, 3]}))).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "Dependency #3 would create a cycle."));
    assert_eq!(deps_rows(1), 0);
}
