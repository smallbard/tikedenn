//! Middlewares d'authentification : `require_token` (API, MCP) et
//! `require_auth` (UI), redirection après connexion (`is_local_path`).

use super::TestApp;
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::json;

const GET: Method = Method::GET;
const POST: Method = Method::POST;

#[tokio::test]
async fn api_requires_a_valid_bearer_token() {
    let t = TestApp::new();
    let token = t.token(1, "claude", "write");
    let r = t.api(GET, "/api/v1/me", None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(r.error().contains("Authorization: Bearer"), "{}", r.body);
    let r = t.api(GET, "/api/v1/me", Some("tkd_nope"), None).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::UNAUTHORIZED, "Invalid or revoked token."));
    // Autre schéma d'authentification que Bearer : refusé.
    let req = Request::builder()
        .uri("/api/v1/me")
        .header(header::AUTHORIZATION, format!("Basic {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(t.send(req).await.status, StatusCode::UNAUTHORIZED);
    // MCP : même garde.
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    assert_eq!(t.api(POST, "/mcp", None, Some(ping)).await.status, StatusCode::UNAUTHORIZED);

    // Token valide : identité de l'agent, date de dernier usage.
    let r = t.api(GET, "/api/v1/me", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json(), json!({"username": "alice", "token": "claude", "scope": "write"}));
    let used: Option<String> =
        t.conn().query_row("SELECT last_used_at FROM api_tokens WHERE name = 'claude'", [], |r| r.get(0)).unwrap();
    assert!(used.is_some());

    // Token révoqué : refusé.
    t.exec("DELETE FROM api_tokens WHERE name = 'claude'");
    assert_eq!(t.api(GET, "/api/v1/me", Some(&token), None).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_api_routes_are_json_404_and_cookies_do_not_open_the_api() {
    let t = TestApp::new();
    let r = t.api(GET, "/api/v1/nope", None, None).await;
    assert_eq!((r.status, r.error().as_str()), (StatusCode::NOT_FOUND, "API route not found."));
    // Une session humaine n'authentifie pas l'API.
    let s = t.login(1);
    let r = t.page(Some(&s), "/api/v1/me").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn read_only_tokens_only_read() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'todo')");
    let read = t.token(1, "viewer", "read");
    let r = t.api(GET, "/api/v1/me", Some(&read), None).await;
    assert_eq!(r.json()["scope"], "read");
    assert_eq!(t.api(GET, "/api/v1/tasks", Some(&read), None).await.status, StatusCode::OK);
    assert_eq!(t.api(GET, "/api/v1/tasks/1", Some(&read), None).await.status, StatusCode::OK);
    let writes = [
        (POST, "/api/v1/tasks", Some(json!({"title": "x"}))),
        (Method::PATCH, "/api/v1/tasks/1", Some(json!({"title": "x"}))),
        (POST, "/api/v1/tasks/1/claim", None),
        (POST, "/api/v1/tasks/claim-next", None),
        (POST, "/api/v1/tasks/1/release", None),
        (POST, "/api/v1/tasks/1/move", Some(json!({"status": "progress"}))),
        (POST, "/api/v1/tasks/1/comments", Some(json!({"body": "hi"}))),
    ];
    for (method, path, body) in writes {
        let r = t.api(method.clone(), path, Some(&read), body).await;
        assert_eq!((r.status, r.error().as_str()), (StatusCode::FORBIDDEN, "This token is read-only."), "{method} {path}");
    }
    assert_eq!(t.status(1), "todo");
    assert_eq!(t.task_field::<String>(1, "title"), "a");
    assert!(t.log(1).is_empty());
    // /mcp reste accessible (les outils d'écriture y sont filtrés : voir mcp.rs).
    let r = t.mcp(&read, json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn tokens_are_rate_limited_independently() {
    let t = TestApp::new();
    let a = t.token(1, "busy", "write");
    let b = t.token(1, "quiet", "write");
    for i in 0..crate::tokens::RATE_LIMIT_PER_MINUTE {
        let r = t.api(GET, "/api/v1/me", Some(&a), None).await;
        assert_eq!(r.status, StatusCode::OK, "request {i}");
    }
    let r = t.api(GET, "/api/v1/me", Some(&a), None).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.error(), "Rate limit exceeded; slow down.");
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    assert_eq!(t.mcp(&a, ping).await.status, StatusCode::TOO_MANY_REQUESTS);
    // Un autre token n'est pas concerné.
    assert_eq!(t.api(GET, "/api/v1/me", Some(&b), None).await.status, StatusCode::OK);
}

#[tokio::test]
async fn ui_requires_a_session() {
    let t = TestApp::new();
    t.exec("INSERT INTO tasks (user_id, title, status) VALUES (1, 'a', 'review')");
    // Sans session : vers /login, avec le chemin demandé (et sa query) dans `next`.
    let r = t.page(None, "/dashboard").await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, "/login?next=%2Fdashboard"));
    let r = t.page(None, "/tasks/new?project=3").await;
    assert_eq!(r.location(), "/login?next=%2Ftasks%2Fnew%3Fproject%3D3");
    let r = t.form(None, "/tasks/1/approve", &[]).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, "/login?next=%2Ftasks%2F1%2Fapprove"));
    assert_eq!(t.status(1), "review");
    // Un token d'API n'ouvre pas l'UI.
    let token = t.token(1, "claude", "write");
    let req = Request::builder()
        .uri("/dashboard")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(t.send(req).await.location(), "/login?next=%2Fdashboard");
    // Accueil : présentation sans session, tableau de bord avec.
    assert_eq!(t.page(None, "/").await.status, StatusCode::OK);
    let s = t.login(1);
    assert_eq!(t.page(Some(&s), "/").await.location(), "/dashboard");
    let r = t.page(Some(&s), "/dashboard").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("alice"));
    // Le login reste public.
    assert_eq!(t.page(None, "/login").await.status, StatusCode::OK);
}

#[tokio::test]
async fn forged_revoked_or_expired_sessions_are_refused() {
    let t = TestApp::new();
    let s = t.login(1);
    // Cookie dont la signature ne correspond pas.
    let (name, value) = s.cookie.split_once('=').unwrap();
    let forged = super::Session { cookie: format!("{name}=x{value}"), csrf: s.csrf.clone() };
    assert_eq!(t.page(Some(&forged), "/dashboard").await.location(), "/login?next=%2Fdashboard");
    // Session expirée, puis supprimée côté serveur.
    t.exec("UPDATE sessions SET expires_at = datetime('now', '-1 minute')");
    assert_eq!(t.page(Some(&s), "/dashboard").await.location(), "/login?next=%2Fdashboard");
    let s = t.login(2);
    assert_eq!(t.page(Some(&s), "/dashboard").await.status, StatusCode::OK);
    t.exec("DELETE FROM sessions");
    assert_eq!(t.page(Some(&s), "/dashboard").await.location(), "/login?next=%2Fdashboard");
}

#[tokio::test]
async fn login_redirects_only_to_local_paths() {
    let t = TestApp::new();
    let hash = crate::auth::hash_password("secret-pw").await.unwrap();
    t.conn().execute("UPDATE users SET pass_hash = ?1 WHERE id = 1", [hash]).unwrap();
    let login = |next: &'static str| {
        let t = &t;
        async move { t.form(None, "/login", &[("username", "alice"), ("password", "secret-pw"), ("next", next)]).await }
    };
    let r = login("/tasks/1/edit?project=0").await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, "/tasks/1/edit?project=0"));
    assert!(r.headers[header::SET_COOKIE].to_str().unwrap().starts_with("sid="));
    for evil in ["//evil.com", "https://evil.com", "/\\evil.com", "/\t/evil.com", ""] {
        let r = login(evil).await;
        assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, "/"), "next = {evil:?}");
    }
    // Mauvais mot de passe : pas de session, pas de redirection.
    let r = t.form(None, "/login", &[("username", "alice"), ("password", "nope"), ("next", "/dashboard")]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("Invalid credentials."));
    assert!(!r.headers.contains_key(header::SET_COOKIE));
}
