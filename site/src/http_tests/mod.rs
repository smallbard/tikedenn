//! Tests http de bout en bout : le routeur complet de l'application
//! ([`crate::app`]) sur une base SQLite en mémoire, interrogé requête par
//! requête (`tower::ServiceExt::oneshot`), avec sessions, jetons CSRF et
//! tokens d'API réels.

mod api;
mod mcp;
mod spec;
mod middleware;
mod ui;

use crate::{AppState, Conn, Pool};
use axum::{
    body::Body,
    extract::connect_info::MockConnectInfo,
    http::{header, HeaderMap, Method, Request, StatusCode},
    response::IntoResponse,
    Router,
};
use axum_extra::extract::cookie::{Cookie, Key, SignedCookieJar};
use r2d2_sqlite::SqliteConnectionManager;
use serde_json::Value;
use std::time::Duration;
use tower::ServiceExt;

/// Application de test. Utilisateurs : 1 `alice` (admin), 2 `bob`.
pub struct TestApp {
    app: Router,
    pool: Pool,
    key: Key,
}

/// Session d'un humain : cookie signé et jeton CSRF associé.
pub struct Session {
    cookie: String,
    csrf: String,
}

/// Réponse lue en entier.
pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Resp {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }

    /// Cible d'une redirection.
    pub fn location(&self) -> &str {
        self.headers.get(header::LOCATION).map_or("", |h| h.to_str().unwrap())
    }

    /// Message `error=` d'une redirection (décodé), None sans message.
    pub fn redirect_error(&self) -> Option<String> {
        let query = self.location().split_once('?')?.1;
        let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query).unwrap();
        pairs.into_iter().find(|(k, _)| k == "error").map(|(_, v)| v)
    }

    /// Message d'erreur de l'API (`{"error": …}`).
    pub fn error(&self) -> String {
        self.json()["error"].as_str().unwrap_or_default().to_string()
    }
}

impl TestApp {
    pub fn new() -> Self {
        // Une base en mémoire par connexion : le pool n'en a donc qu'une. Un
        // handler qui en demanderait une seconde en gardant la première
        // échouerait (vite, grâce au délai court) au lieu de passer inaperçu.
        let manager = SqliteConnectionManager::memory()
            .with_init(|c| c.execute_batch("PRAGMA foreign_keys = ON;"));
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .connection_timeout(Duration::from_secs(5))
            .build(manager)
            .unwrap();
        {
            let conn = pool.get().unwrap();
            crate::db::init_app_schema(&conn).unwrap();
            conn.execute_batch(
                "INSERT INTO users (username, email, pass_hash, is_admin) VALUES
                    ('alice', 'alice@x', 'x', 1), ('bob', 'bob@x', 'x', 0);",
            )
            .unwrap();
        }
        let key = Key::from(&[42u8; 64]);
        let state = AppState {
            db: pool.clone(),
            key: key.clone(),
            login_limiter: Default::default(),
            rate_limiter: Default::default(),
        };
        let static_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
        // Adresse du pair (ConnectInfo), exigée par /login.
        let app = crate::app(state, &static_dir).layer(MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 4242))));
        TestApp { app, pool, key }
    }

    pub fn conn(&self) -> Conn {
        self.pool.get().unwrap()
    }

    pub fn exec(&self, sql: &str) {
        self.conn().execute_batch(sql).unwrap();
    }

    /// Valeur d'une colonne d'une tâche.
    pub fn task_field<T: rusqlite::types::FromSql>(&self, id: i64, column: &str) -> T {
        self.conn()
            .query_row(&format!("SELECT {column} FROM tasks WHERE id = ?1"), [id], |r| r.get(0))
            .unwrap()
    }

    pub fn status(&self, id: i64) -> String {
        self.task_field(id, "status")
    }

    /// Corps du journal d'une tâche, du plus ancien au plus récent.
    pub fn log(&self, id: i64) -> Vec<String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT body FROM task_log WHERE task_id = ?1 ORDER BY id").unwrap();
        stmt.query_map([id], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }

    /// Ouvre une session pour l'utilisateur `uid` (comme après /login).
    pub fn login(&self, uid: i64) -> Session {
        let sid = crate::auth::create_session(&self.conn(), uid).unwrap();
        let jar = SignedCookieJar::new(self.key.clone()).add(Cookie::new("sid", sid.clone()));
        let resp = (jar, ()).into_response();
        let set = resp.headers()[header::SET_COOKIE].to_str().unwrap();
        Session { cookie: set.split(';').next().unwrap().to_string(), csrf: crate::csrf::token(&self.key, &sid) }
    }

    /// Crée un token d'API (`scope` : « read » ou « write ») et le renvoie en clair.
    pub fn token(&self, uid: i64, name: &str, scope: &str) -> String {
        let token = format!("tkd_test_{uid}_{name}_{scope}");
        self.conn()
            .execute(
                "INSERT INTO api_tokens (user_id, name, token_hash, scope) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![uid, name, crate::tokens::hash_token(&token), scope],
            )
            .unwrap();
        token
    }

    pub async fn send(&self, req: Request<Body>) -> Resp {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).into_owned() }
    }

    /// Requête de l'API (`token` : Bearer ; `body` : JSON).
    pub async fn api(&self, method: Method, path: &str, token: Option<&str>, body: Option<Value>) -> Resp {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => req.header(header::CONTENT_TYPE, "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        };
        self.send(req.unwrap()).await
    }

    /// Message JSON-RPC (ou lot) envoyé à `POST /mcp`.
    pub async fn mcp(&self, token: &str, msg: Value) -> Resp {
        self.api(Method::POST, "/mcp", Some(token), Some(msg)).await
    }

    /// Appel d'un outil MCP : (texte du résultat, isError).
    pub async fn mcp_tool(&self, token: &str, name: &str, args: Value) -> (String, bool) {
        let msg = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                     "params": {"name": name, "arguments": args}});
        let resp = self.mcp(token, msg).await;
        assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
        let result = &resp.json()["result"];
        (result["content"][0]["text"].as_str().unwrap().to_string(), result["isError"].as_bool().unwrap())
    }

    /// Page de l'UI (GET), avec ou sans session.
    pub async fn page(&self, session: Option<&Session>, path: &str) -> Resp {
        let mut req = Request::builder().uri(path);
        if let Some(s) = session {
            req = req.header(header::COOKIE, &s.cookie);
        }
        self.send(req.body(Body::empty()).unwrap()).await
    }

    /// Formulaire de l'UI (POST urlencodé), jeton CSRF ajouté pour une session.
    pub async fn form(&self, session: Option<&Session>, path: &str, fields: &[(&str, &str)]) -> Resp {
        let mut fields: Vec<(&str, &str)> = fields.to_vec();
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(s) = session {
            req = req.header(header::COOKIE, &s.cookie);
            fields.push(("_csrf", &s.csrf));
        }
        let body = serde_urlencoded::to_string(&fields).unwrap();
        self.send(req.body(Body::from(body)).unwrap()).await
    }
}
