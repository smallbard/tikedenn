//! Protection CSRF de la zone authentifiée par cookie.
//!
//! `SameSite=Lax` ne suffit pas : les autres applications des sous-domaines
//! du même site sont « same-site » et peuvent donc POSTer avec le cookie de
//! session. Toute requête non sûre (POST…) de la zone protégée doit donc :
//!
//! 1. venir de la même origine quand le navigateur le dit : `Sec-Fetch-Site`
//!    doit valoir `same-origin` (ou `none`), à défaut `Origin` doit désigner
//!    l'hôte du serveur ;
//! 2. porter le jeton CSRF de la session (jeton « synchronizer » sans état :
//!    HMAC de la clé du serveur et du jeton de session), dans l'en-tête
//!    `X-CSRF-Token` (fetch, htmx) ou le champ de formulaire `_csrf`
//!    (formulaires urlencoded ou multipart).
//!
//! Sinon : 403. L'API des agents (token Bearer, pas de cookie) n'est pas
//! concernée.

use crate::auth;
use crate::AppState;
use axum::{
    body::{Body, Bytes},
    extract::{FromRequest, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use axum_extra::extract::cookie::{Key, SignedCookieJar};
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// Nom du champ de formulaire portant le jeton.
pub const FIELD: &str = "_csrf";
/// En-tête portant le jeton (fetch, htmx).
pub const HEADER: &str = "x-csrf-token";

/// Jeton CSRF de la session `session` : HMAC-SHA256 (hex) du jeton de
/// session, sous une clé dérivée de la clé du serveur. Stable pendant toute
/// la session, il change avec elle (connexion) et ne se devine pas sans la
/// clé du serveur.
pub fn token(key: &Key, session: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.signing()).expect("HMAC accepts any key length");
    mac.update(b"tikedenn-csrf-v1\0");
    mac.update(session.as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Comparaison en temps constant (longueurs publiques).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn forbidden(msg: &'static str) -> Response {
    (StatusCode::FORBIDDEN, msg).into_response()
}

/// Hôte (`host[:port]`, en minuscules) d'une origine `scheme://host[:port]`.
fn origin_host(origin: &str) -> Option<String> {
    let rest = origin.split_once("://")?.1;
    (!rest.is_empty() && !rest.contains('/')).then(|| rest.to_ascii_lowercase())
}

/// Vérifie la provenance déclarée par le navigateur. `Sec-Fetch-Site` fait
/// foi quand il est présent (navigateurs récents) ; sinon `Origin` doit
/// désigner l'hôte demandé (`Host`, ou `X-Forwarded-Host` derrière un proxy).
/// Sans aucun des deux (vieux navigateurs, clients non-navigateurs), seul le
/// jeton protège.
fn check_origin(headers: &HeaderMap) -> Result<(), &'static str> {
    let get = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(site) = get("sec-fetch-site") {
        return match site {
            "same-origin" | "none" => Ok(()),
            _ => Err("Cross-origin request refused."),
        };
    }
    let Some(origin) = get("origin") else { return Ok(()) };
    let origin = origin_host(origin).ok_or("Cross-origin request refused.")?;
    let hosts = [get("host"), get("x-forwarded-host")];
    if hosts.into_iter().flatten().any(|h| h.trim().eq_ignore_ascii_case(&origin)) {
        Ok(())
    } else {
        Err("Cross-origin request refused.")
    }
}

/// Jeton présent dans le corps d'un formulaire (urlencoded ou multipart).
async fn token_in_body(headers: &HeaderMap, body: &Bytes) -> Option<String> {
    let ctype = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let mime = ctype.split(';').next()?.trim().to_ascii_lowercase();
    match mime.as_str() {
        "application/x-www-form-urlencoded" => {
            let pairs: Vec<(String, String)> = serde_urlencoded::from_bytes(body).ok()?;
            pairs.into_iter().find(|(k, _)| k == FIELD).map(|(_, v)| v)
        }
        "multipart/form-data" => {
            let req = Request::builder()
                .method(Method::POST)
                .header(header::CONTENT_TYPE, ctype)
                .body(Body::from(body.clone()))
                .ok()?;
            let mut mp = axum::extract::Multipart::from_request(req, &()).await.ok()?;
            while let Ok(Some(field)) = mp.next_field().await {
                if field.name() == Some(FIELD) {
                    return field.text().await.ok();
                }
            }
            None
        }
        _ => None,
    }
}

/// Taille maximale d'un corps lu pour y chercher le jeton (celle des routes
/// protégées : fichier de 10 Mo + overhead multipart).
pub const MAX_BODY: usize = 11 * 1024 * 1024;

/// Middleware : refuse (403) toute requête non sûre de provenance étrangère
/// ou sans le jeton CSRF de la session. Sans session, il n'y a rien à
/// protéger (la zone protégée est de toute façon gardée par `require_auth`).
pub async fn protect(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    req: Request,
    next: Next,
) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    let Some(session) = auth::session_token(&jar) else {
        return next.run(req).await;
    };
    if let Err(msg) = check_origin(req.headers()) {
        return forbidden(msg);
    }
    let expected = token(&state.key, &session);
    let in_header = req.headers().get(HEADER).map(|v| v.as_bytes().to_vec());
    if let Some(sent) = in_header {
        return if same(&sent, expected.as_bytes()) {
            next.run(req).await
        } else {
            forbidden(MISSING)
        };
    }
    // Formulaire classique : le jeton est dans le corps, lu puis rendu tel
    // quel au handler.
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.").into_response(),
    };
    match token_in_body(&parts.headers, &bytes).await {
        Some(sent) if same(sent.as_bytes(), expected.as_bytes()) => {
            next.run(Request::from_parts(parts, Body::from(bytes))).await
        }
        _ => forbidden(MISSING),
    }
}

const MISSING: &str = "Missing or invalid CSRF token: reload the page and try again.";

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn token_depends_on_key_and_session() {
        let k1 = Key::from(&[1u8; 64]);
        let k2 = Key::from(&[2u8; 64]);
        assert_eq!(token(&k1, "abc"), token(&k1, "abc"));
        assert_eq!(token(&k1, "abc").len(), 64);
        assert_ne!(token(&k1, "abc"), token(&k1, "abd"));
        assert_ne!(token(&k1, "abc"), token(&k2, "abc"));
    }

    #[test]
    fn constant_time_compare() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }

    #[test]
    fn origin_rules() {
        // Sec-Fetch-Site fait foi.
        assert!(check_origin(&headers(&[("sec-fetch-site", "same-origin")])).is_ok());
        assert!(check_origin(&headers(&[("sec-fetch-site", "none")])).is_ok());
        assert!(check_origin(&headers(&[("sec-fetch-site", "same-site")])).is_err());
        assert!(check_origin(&headers(&[("sec-fetch-site", "cross-site")])).is_err());
        assert!(check_origin(&headers(&[
            ("sec-fetch-site", "same-site"),
            ("origin", "https://tikedenn.example"),
            ("host", "tikedenn.example"),
        ]))
        .is_err());
        // À défaut, Origin contre Host / X-Forwarded-Host.
        assert!(check_origin(&headers(&[("origin", "https://Tikedenn.example"), ("host", "tikedenn.example")])).is_ok());
        assert!(check_origin(&headers(&[("origin", "http://127.0.0.1:3003"), ("host", "127.0.0.1:3003")])).is_ok());
        assert!(check_origin(&headers(&[
            ("origin", "https://tikedenn.example"),
            ("host", "127.0.0.1:3003"),
            ("x-forwarded-host", "tikedenn.example"),
        ]))
        .is_ok());
        assert!(check_origin(&headers(&[("origin", "https://other.example"), ("host", "tikedenn.example")])).is_err());
        assert!(check_origin(&headers(&[("origin", "null"), ("host", "tikedenn.example")])).is_err());
        // Ni l'un ni l'autre : seul le jeton protège.
        assert!(check_origin(&headers(&[("host", "tikedenn.example")])).is_ok());
    }

    // --- Middleware de bout en bout (routeur minimal + session réelle). ---

    use axum::{routing::post, Router};
    use axum_extra::extract::cookie::Cookie;
    use r2d2_sqlite::SqliteConnectionManager;
    use tower::ServiceExt;

    struct Env {
        app: Router,
        cookie: String,
        token: String,
    }

    fn env() -> Env {
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(SqliteConnectionManager::memory())
            .unwrap();
        let conn = pool.get().unwrap();
        crate::db::init_app_schema(&conn).unwrap();
        conn.execute("INSERT INTO users (username, email, pass_hash) VALUES ('alice', 'a@x', 'x')", []).unwrap();
        let session = auth::create_session(&conn, 1).unwrap();
        drop(conn);
        let key = Key::from(&[7u8; 64]);
        let state = AppState { db: pool, key: key.clone(), login_limiter: Default::default(), rate_limiter: Default::default() };
        // Valeur signée du cookie de session, telle que la pose le serveur.
        let jar = SignedCookieJar::new(key.clone()).add(Cookie::new("sid", session.clone()));
        let resp = (jar, ()).into_response();
        let set = resp.headers()[header::SET_COOKIE].to_str().unwrap();
        let cookie = set.split(';').next().unwrap().to_string();
        // Le handler renvoie le corps reçu : il doit arriver intact.
        let app = Router::new()
            .route("/x", post(|body: Bytes| async move { body }).get(|| async { "get" }))
            .route_layer(axum::middleware::from_fn_with_state(state.clone(), protect))
            .with_state(state);
        Env { app, cookie, token: token(&key, &session) }
    }

    async fn send(env: &Env, req: axum::http::request::Builder, body: impl Into<Body>) -> (StatusCode, String) {
        let req = req.uri("/x").header(header::COOKIE, &env.cookie).body(body.into()).unwrap();
        let resp = env.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn form() -> axum::http::request::Builder {
        Request::builder().method(Method::POST).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
    }

    #[tokio::test]
    async fn post_without_token_is_refused() {
        let env = env();
        assert_eq!(send(&env, form(), "status=done").await.0, StatusCode::FORBIDDEN);
        assert_eq!(send(&env, form(), "status=done&_csrf=bad").await.0, StatusCode::FORBIDDEN);
        let wrong = form().header(HEADER, "bad");
        assert_eq!(send(&env, wrong, "status=done").await.0, StatusCode::FORBIDDEN);
        // GET n'est pas concerné.
        let get = Request::builder().method(Method::GET);
        assert_eq!(send(&env, get, Body::empty()).await, (StatusCode::OK, "get".into()));
    }

    #[tokio::test]
    async fn token_in_form_or_header_is_accepted() {
        let env = env();
        let body = format!("status=done&_csrf={}", env.token);
        assert_eq!(send(&env, form(), body.clone()).await, (StatusCode::OK, body));
        let fetch = form().header(HEADER, &env.token).header("sec-fetch-site", "same-origin");
        assert_eq!(send(&env, fetch, "status=done").await, (StatusCode::OK, "status=done".into()));
    }

    #[tokio::test]
    async fn foreign_origin_is_refused_even_with_token() {
        let env = env();
        let body = format!("_csrf={}", env.token);
        let same_site = form().header("sec-fetch-site", "same-site").header(HEADER, &env.token);
        assert_eq!(send(&env, same_site, body.clone()).await.0, StatusCode::FORBIDDEN);
        let other = form().header("origin", "https://evil.example").header("host", "tikedenn.example");
        assert_eq!(send(&env, other, body.clone()).await.0, StatusCode::FORBIDDEN);
        let ok = form().header("origin", "https://tikedenn.example").header("host", "tikedenn.example");
        assert_eq!(send(&env, ok, body).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn multipart_token_is_read_and_body_forwarded_intact() {
        let env = env();
        let multipart = |tok: &str| {
            format!(
                "--B\r\nContent-Disposition: form-data; name=\"_csrf\"\r\n\r\n{tok}\r\n\
                 --B\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\
                 Content-Type: text/plain\r\n\r\nhello\r\n--B--\r\n"
            )
        };
        let req = || Request::builder().method(Method::POST).header(header::CONTENT_TYPE, "multipart/form-data; boundary=B");
        let body = multipart(&env.token);
        assert_eq!(send(&env, req(), body.clone()).await, (StatusCode::OK, body));
        assert_eq!(send(&env, req(), multipart("bad")).await.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn no_session_means_nothing_to_protect() {
        let env = env();
        let req = form().uri("/x").body(Body::from("a=1")).unwrap();
        assert_eq!(env.app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);
    }
}
