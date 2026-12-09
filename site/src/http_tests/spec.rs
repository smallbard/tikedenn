//! Spec-driven : type et spec des tâches (API, MCP, UI), question bloquante
//! d'un agent et réponse humaine, pages des specs.

use super::TestApp;
use axum::http::{Method, StatusCode};
use serde_json::json;

const POST: Method = Method::POST;
const PATCH: Method = Method::PATCH;

#[tokio::test]
async fn tasks_carry_their_kind_and_spec() {
    let t = TestApp::new();
    t.exec("INSERT INTO projects (name) VALUES ('P')");
    let claude = t.token(1, "claude", "write");
    let body = json!({"title": "Split export", "project": "P", "kind": "breakdown", "spec_ref": "/specs/001-export/"});
    let r = t.api(POST, "/api/v1/tasks", Some(&claude), Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let task = r.json();
    assert_eq!((task["kind"].as_str(), task["spec_ref"].as_str()), (Some("breakdown"), Some("specs/001-export")));
    assert_eq!(task["awaiting_answer"].as_bool(), Some(false));
    // Type inconnu, chemin hors du dépôt, découpage sans spec : refusés.
    for bad in [
        json!({"title": "x", "kind": "deploy"}),
        json!({"title": "x", "spec_ref": "../etc"}),
        json!({"title": "x", "kind": "plan"}),
    ] {
        let r = t.api(POST, "/api/v1/tasks", Some(&claude), Some(bad)).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    }
    // Sans type : implement.
    let r = t.api(POST, "/api/v1/tasks", Some(&claude), Some(json!({"title": "Code it"}))).await;
    assert_eq!(r.json()["kind"].as_str(), Some("implement"));

    // Un agent qui change le type ou la spec d'une tâche todo la renvoie en draft.
    t.exec("UPDATE tasks SET status = 'todo' WHERE id = 2");
    let r = t.api(PATCH, "/api/v1/tasks/2", Some(&claude), Some(json!({"spec_ref": "specs/001-export"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(t.status(2), "draft");
    assert!(t.log(2).contains(&"Updated spec".to_string()));

    // MCP : mêmes champs.
    let (text, err) = t
        .mcp_tool(&claude, "create_task", json!({"title": "Plan it", "kind": "plan", "spec_ref": "specs/001-export"}))
        .await;
    assert!(!err, "{text}");
    assert!(text.contains("\"kind\": \"plan\""), "{text}");

    // UI : création préremplie depuis la page d'une spec, puis enregistrement.
    let s = t.login(1);
    let page = t.page(Some(&s), "/tasks/new?project=1&kind=plan&spec=specs/001-export").await;
    assert!(page.body.contains(r#"<option value="plan" selected>"#), "{}", page.body);
    assert!(page.body.contains(r#"value="specs/001-export""#));
    let r = t
        .form(Some(&s), "/tasks", &[("title", "Write spec"), ("project", "1"), ("kind", "specify"), ("spec_ref", ""), ("filter", "1")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(t.task_field::<String>(4, "kind"), "specify");
    let r = t.form(Some(&s), "/tasks", &[("title", "Bad"), ("kind", "breakdown"), ("filter", "1")]).await;
    assert!(r.redirect_error().unwrap().contains("needs the spec"), "{:?}", r.redirect_error());
    assert!(r.location().contains("kind=breakdown"), "{}", r.location());
    // Édition : type et spec modifiés, journalisés.
    let r = t
        .form(
            Some(&s),
            "/tasks/4",
            &[("title", "Write spec"), ("project", "1"), ("kind", "specify"), ("spec_ref", "specs/002-new"), ("filter", "1")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(t.task_field::<String>(4, "spec_ref"), "specs/002-new");
    // Carte : badges du type et de la spec.
    let board = t.page(Some(&s), "/dashboard").await;
    assert!(board.body.contains("📝 spec") && board.body.contains("📄 specs/002-new"), "{}", board.body);
}

#[tokio::test]
async fn an_agent_question_waits_for_a_human_answer() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo'), (1, 'b', 'todo')");
    let claude = t.token(1, "claude", "write");
    let reader = t.token(1, "reader", "read");
    assert_eq!(t.api(POST, "/api/v1/tasks/1/claim", Some(&claude), None).await.status, StatusCode::OK);
    let q = json!({"body": "Which date format?"});
    let r = t.api(POST, "/api/v1/tasks/1/question", Some(&reader), Some(q.clone())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = t.api(POST, "/api/v1/tasks/1/question", Some(&claude), Some(q)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let task = r.json();
    assert_eq!((task["status"].as_str(), task["awaiting_answer"].as_bool()), (Some("todo"), Some(true)));
    // L'agent suivant prend l'autre tâche.
    let r = t.api(POST, "/api/v1/tasks/claim-next", Some(&claude), Some(json!({}))).await;
    assert_eq!(r.json()["id"].as_i64(), Some(2));
    let r = t.api(POST, "/api/v1/tasks/claim-next", Some(&claude), Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    // MCP : question sur une tâche non détenue → erreur.
    let (text, err) = t.mcp_tool(&claude, "ask_question", json!({"id": 1, "question": "again?"})).await;
    assert!(err, "{text}");

    // L'humain voit le badge, la carte et la question, puis répond.
    let s = t.login(2);
    let board = t.page(Some(&s), "/dashboard").await;
    assert!(board.body.contains("To answer <span class=\"count\">1</span>"), "{}", board.body);
    assert!(board.body.contains("❓ question"));
    let edit = t.page(Some(&s), "/tasks/1/edit").await;
    assert!(edit.body.contains("Question from the agent") && edit.body.contains("Which date format?"), "{}", edit.body);
    let r = t.form(Some(&s), "/tasks/1/answer", &[("body", " "), ("filter", "0")]).await;
    assert!(r.redirect_error().is_some());
    let r = t.form(Some(&s), "/tasks/1/answer", &[("body", "ISO 8601"), ("filter", "0")]).await;
    assert_eq!((r.status, r.redirect_error()), (StatusCode::SEE_OTHER, None));
    assert!(!t.task_field::<bool>(1, "awaiting_answer"));
    assert_eq!(t.log(1).last().unwrap(), "ISO 8601");
    let r = t.form(Some(&s), "/tasks/1/answer", &[("body", "again"), ("filter", "0")]).await;
    assert!(r.redirect_error().unwrap().contains("No question"));
    let edit = t.page(Some(&s), "/tasks/1/edit").await;
    assert!(!edit.body.contains("Question from the agent"));
    // L'agent peut la reprendre.
    let r = t.api(POST, "/api/v1/tasks/claim-next", Some(&claude), Some(json!({}))).await;
    assert_eq!(r.json()["id"].as_i64(), Some(1));
}

#[tokio::test]
async fn spec_pages_need_a_repository_and_a_valid_path() {
    let t = TestApp::new();
    t.exec(
        "INSERT INTO projects (name, spec_dir) VALUES ('P', 'docs/specs');
         INSERT INTO tasks (user_id, project_id, title, kind, spec_ref, acceptance) VALUES
            (1, 1, 'Export', 'implement', 'docs/specs/001-export', 'Covers FR-001');",
    );
    let s = t.login(1);
    assert_eq!(t.page(None, "/projects/1/specs").await.status, StatusCode::SEE_OTHER);
    assert_eq!(t.page(Some(&s), "/projects/9/specs").await.status, StatusCode::NOT_FOUND);
    // Sans dépôt : erreur expliquée, les specs référencées par des tâches restent listées.
    let r = t.page(Some(&s), "/projects/1/specs").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("specs live in the project&#x27;s repository") || r.body.contains("no valid git repository"), "{}", r.body);
    assert!(r.body.contains("docs/specs/001-export") && r.body.contains("<code>docs/specs/</code>"), "{}", r.body);
    for bad in ["", "../x", "/etc/passwd"] {
        let r = t.page(Some(&s), &format!("/projects/1/specs/view?path={bad}")).await;
        assert!(r.status == StatusCode::BAD_REQUEST || bad == "/etc/passwd", "{bad}: {}", r.status);
    }
    let r = t.page(Some(&s), "/projects/1/specs/view?path=docs/specs/001-export").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("#1 Export") && r.body.contains("<code>FR-001</code>"), "{}", r.body);
    assert!(r.body.contains("kind=breakdown&amp;spec=docs%2Fspecs%2F001-export"), "{}", r.body);
    // Projet : dossier des specs validé.
    let r = t.form(Some(&s), "/projects/1", &[("name", "P"), ("spec_dir", "../x")]).await;
    assert!(r.redirect_error().unwrap().contains("Specs folder"));
}
