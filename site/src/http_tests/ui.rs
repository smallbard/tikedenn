//! Actions humaines de l'UI : revue (approbation, demande de
//! modifications), libération, édition d'une tâche — formulaires réels,
//! avec session et jeton CSRF.

use super::TestApp;
use axum::http::StatusCode;

const EDIT_1: &str = "/tasks/1/edit?project=0";

#[tokio::test]
async fn approve_moves_a_reviewed_task_to_deploy() {
    let t = TestApp::new();
    t.exec(
        "INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'review'), (1, 'b', 'progress'), (1, 'c', 'review');
         UPDATE tasks SET branch = 'task/3-c' WHERE id = 3;",
    );
    let s = t.login(1);
    // Mauvais jeton CSRF : refusé.
    let forged = super::Session { cookie: s.cookie.clone(), csrf: "bad".into() };
    assert_eq!(t.form(Some(&forged), "/tasks/1/approve", &[]).await.status, StatusCode::FORBIDDEN);
    assert_eq!(t.status(1), "review");

    // Tâche sans branche : approuvée sans commit, commentaire au journal.
    let r = t.form(Some(&s), "/tasks/1/approve", &[("body", " Nice work "), ("filter", "0")]).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, EDIT_1));
    assert_eq!(t.status(1), "deploy");
    assert_eq!(t.task_field::<String>(1, "approved_sha"), "");
    assert_eq!(t.log(1), ["review → deploy", "Approved (no branch): Nice work"]);
    // Plus en revue : refus (pas de double approbation).
    let r = t.form(Some(&s), "/tasks/1/approve", &[]).await;
    assert_eq!(r.redirect_error().as_deref(), Some("Only a task in review can be approved."));
    let r = t.form(Some(&s), "/tasks/2/approve", &[]).await;
    assert_eq!(r.redirect_error().as_deref(), Some("Only a task in review can be approved."));
    assert_eq!(t.status(2), "progress");
    // Commentaire trop long.
    let long = "x".repeat(crate::review::MAX_LOG_BODY + 1);
    let r = t.form(Some(&s), "/tasks/3/approve", &[("body", &long)]).await;
    assert_eq!(r.redirect_error().as_deref(), Some("The comment is too long."));
    // Branche sans projet (dépôt git) : rien à figer, refus.
    let r = t.form(Some(&s), "/tasks/3/approve", &[]).await;
    assert_eq!(
        r.redirect_error().as_deref(),
        Some("Cannot approve: the task has a branch but no project (git repository).")
    );
    assert_eq!(t.status(3), "review");
    // Tâche absente.
    let r = t.form(Some(&s), "/tasks/99/approve", &[]).await;
    assert_eq!(r.redirect_error().as_deref(), Some("Only a task in review can be approved."));
}

#[tokio::test]
async fn approve_refuses_the_base_branch() {
    let t = TestApp::new();
    t.exec(
        "INSERT INTO projects (name, git_repo, default_branch) VALUES ('p', 'https://example.com/p.git', 'main');
         INSERT INTO tasks (user_id, project_id, title, status, branch) VALUES (1, 1, 'a', 'review', 'main');",
    );
    let s = t.login(1);
    let r = t.form(Some(&s), "/tasks/1/approve", &[]).await;
    let err = r.redirect_error().unwrap();
    assert!(err.starts_with("Cannot approve: the task branch `main` is the base branch"), "{err}");
    assert_eq!(t.status(1), "review");
}

#[tokio::test]
async fn request_changes_sends_the_task_back_with_feedback() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'review'), (1, 'b', 'todo')");
    let s = t.login(2);
    // Retour obligatoire.
    let r = t.form(Some(&s), "/tasks/1/request-changes", &[("body", "  ")]).await;
    assert_eq!(r.redirect_error().as_deref(), Some("Explain which changes are needed."));
    assert_eq!(t.status(1), "review");
    let r = t.form(Some(&s), "/tasks/1/request-changes", &[("body", "Add tests."), ("filter", "0")]).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, EDIT_1));
    assert_eq!(t.status(1), "todo");
    assert_eq!(t.log(1), ["Changes requested: Add tests.", "review → todo"]);
    let author: String = t.conn().query_row("SELECT author FROM task_log WHERE task_id = 1 LIMIT 1", [], |r| r.get(0)).unwrap();
    assert_eq!(author, "bob");
    // Plus en revue : refus, rien n'est journalisé.
    for id in [1, 2] {
        let r = t.form(Some(&s), &format!("/tasks/{id}/request-changes"), &[("body", "Again.")]).await;
        assert_eq!(r.redirect_error().as_deref(), Some("Only a task in review can be sent back."));
    }
    assert_eq!(t.log(1).len(), 2);
    assert!(t.log(2).is_empty());
}

#[tokio::test]
async fn humans_release_an_agent_claim() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo')");
    let claude = t.token(2, "claude", "write");
    let r = t.api(axum::http::Method::POST, "/api/v1/tasks/1/claim", Some(&claude), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let s = t.login(1);
    let r = t.form(Some(&s), "/tasks/1/release", &[("filter", "0")]).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, EDIT_1));
    assert_eq!((t.status(1), t.task_field::<String>(1, "claimed_by")), ("progress".into(), String::new()));
    assert_eq!(t.task_field::<Option<String>>(1, "claimed_until"), None);
    assert_eq!(t.log(1).last().unwrap(), "Released (was claimed by bob/claude)");
    // Tâche absente.
    let r = t.form(Some(&s), "/tasks/9/release", &[]).await;
    assert_eq!(r.redirect_error().as_deref(), Some("Task not found."));
}

#[tokio::test]
async fn update_task_saves_fields_and_moves_the_task() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, description, status) VALUES (1, 'a', 'old', 'todo'), (1, 'b', '', 'todo')");
    let s = t.login(1);
    let fields = [
        ("title", "a2"),
        ("description", "new spec"),
        ("priority", "2"),
        ("branch", "task/1-a"),
        ("depends_on", "#2, 2 2"),
        ("filter", "0"),
    ];
    let r = t.form(Some(&s), "/tasks/1", &fields).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, EDIT_1));
    assert_eq!(t.task_field::<String>(1, "title"), "a2");
    assert_eq!(t.task_field::<String>(1, "description"), "new spec");
    assert_eq!(t.task_field::<i64>(1, "priority"), 2);
    assert_eq!(t.task_field::<String>(1, "branch"), "task/1-a");
    let deps: i64 = t.conn().query_row("SELECT COUNT(*) FROM task_deps WHERE task_id = 1", [], |r| r.get(0)).unwrap();
    assert_eq!(deps, 1);
    assert_eq!(t.log(1), ["Branch set to `task/1-a`", "Updated title, description, priority, dependencies"]);

    // Bouton d'état : les champs sont enregistrés, puis la tâche change d'état.
    t.exec("DELETE FROM task_deps");
    let r = t.form(Some(&s), "/tasks/1", &[("title", "a2"), ("description", "new spec"), ("priority", "2"), ("branch", "task/1-a"), ("status", "review")]).await;
    assert_eq!(r.redirect_error(), None, "{}", r.location());
    assert_eq!(t.status(1), "review");
    assert_eq!(t.log(1).last().unwrap(), "todo → review");

    // Refus : état inconnu, titre vide, branche invalide, dépendance à soi-même.
    for (field, value, msg) in [
        ("status", "shipped", "Unknown task state."),
        ("title", " ", "Task title must be 1 to 200 characters."),
        ("branch", "a..b", "Invalid branch name."),
        ("depends_on", "1", "A task cannot depend on itself."),
    ] {
        let mut f = vec![("title", "a2"), ("description", "new spec"), ("priority", "2"), ("branch", "task/1-a")];
        f.retain(|(k, _)| *k != field);
        f.push((field, value));
        let r = t.form(Some(&s), "/tasks/1", &f).await;
        assert_eq!(r.redirect_error().as_deref(), Some(msg), "{field}");
    }
    assert_eq!((t.status(1), t.task_field::<String>(1, "title")), ("review".into(), "a2".into()));
    let r = t.form(Some(&s), "/tasks/99", &[("title", "x")]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn update_task_detects_concurrent_edits() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo')");
    let s = t.login(1);
    let opened = [("orig_title", "a"), ("orig_branch", ""), ("orig_priority", "1"), ("orig_description", "")];
    // Un agent pose la branche pendant que l'humain édite le titre : les deux sont gardés.
    t.exec("UPDATE tasks SET branch = 'task/1-a'");
    let mut f = vec![("title", "renamed"), ("branch", ""), ("priority", "1")];
    f.extend(opened);
    let r = t.form(Some(&s), "/tasks/1", &f).await;
    assert_eq!(r.redirect_error(), None);
    assert_eq!(t.task_field::<String>(1, "title"), "renamed");
    assert_eq!(t.task_field::<String>(1, "branch"), "task/1-a");
    // Même champ changé des deux côtés : conflit, rien n'est écrit.
    t.exec("UPDATE tasks SET title = 'by agent'");
    let r = t.form(Some(&s), "/tasks/1", &[("title", "by human"), ("orig_title", "renamed")]).await;
    assert!(r.redirect_error().unwrap().starts_with("Not saved: the title of this task changed"), "{}", r.location());
    assert_eq!(t.task_field::<String>(1, "title"), "by agent");
}

#[tokio::test]
async fn moving_to_deploy_from_the_edit_page_approves() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'progress')");
    let s = t.login(1);
    let r = t.form(Some(&s), "/tasks/1", &[("title", "a"), ("status", "deploy")]).await;
    assert_eq!(r.redirect_error(), None, "{}", r.location());
    assert_eq!(t.status(1), "deploy");
    assert_eq!(t.log(1), ["progress → deploy", "Approved (no branch)"]);
}
