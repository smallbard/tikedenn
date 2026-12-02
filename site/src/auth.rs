use crate::web::render;
use crate::AppState;
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use askama::Template;
use axum::{
    extract::{Query, State},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use rand::RngCore;
use rusqlite::Connection;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct CurrentUser {
    pub id: i64,
    pub username: String,
    pub is_admin: bool,
    /// Tâches en attente de revue (badge de la navigation).
    pub to_review: i64,
}

/// Nom du cookie de session (jeton aléatoire, voir `sessions` dans db.rs).
/// L'ancien cookie `uid` (id utilisateur) n'est plus lu.
const SESSION_COOKIE: &str = "sid";

/// Durée de vie d'une session : au-delà, il faut se reconnecter.
pub const SESSION_DAYS: i64 = 30;

/// SHA-256 (hex) d'un jeton de session : seul ce hachage est stocké.
fn hash_session_token(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Crée une session pour `uid` et renvoie son jeton (32 octets aléatoires en
/// hexadécimal). Les sessions expirées de tous les comptes sont purgées au
/// passage.
pub fn create_session(conn: &Connection, uid: i64) -> rusqlite::Result<String> {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    conn.execute("DELETE FROM sessions WHERE expires_at <= datetime('now')", [])?;
    conn.execute(
        "INSERT INTO sessions (token_hash, user_id, expires_at)
         VALUES (?1, ?2, datetime('now', ?3))",
        rusqlite::params![hash_session_token(&token), uid, format!("+{SESSION_DAYS} days")],
    )?;
    Ok(token)
}

/// Id du compte de la session `token`, si elle existe et n'a pas expiré.
pub fn session_user(conn: &Connection, token: &str) -> Option<i64> {
    conn.query_row(
        "SELECT user_id FROM sessions WHERE token_hash = ?1 AND expires_at > datetime('now')",
        [hash_session_token(token)],
        |r| r.get(0),
    )
    .ok()
}

/// Révoque toutes les sessions du compte `uid`, sauf celle de jeton `keep`
/// (la session de l'auteur du changement, s'il modifie son propre compte).
pub fn revoke_sessions(conn: &Connection, uid: i64, keep: Option<&str>) -> rusqlite::Result<usize> {
    let keep = keep.map(hash_session_token).unwrap_or_default();
    conn.execute(
        "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
        rusqlite::params![uid, keep],
    )
}

/// Jeton de session porté par le cookie signé, s'il y en a un.
pub fn session_token(jar: &SignedCookieJar) -> Option<String> {
    jar.get(SESSION_COOKIE).map(|c| c.value().to_string())
}

/// Utilisateur courant d'après le cookie de session signé : la session doit
/// exister côté serveur et ne pas avoir expiré.
pub fn current_user(state: &AppState, jar: &SignedCookieJar) -> Option<CurrentUser> {
    let token = session_token(jar)?;
    let conn = state.db.get().ok()?;
    let uid = session_user(&conn, &token)?;
    conn.query_row(
        "SELECT id, username, is_admin, (SELECT COUNT(*) FROM tasks WHERE status = 'review')
         FROM users WHERE id = ?1",
        [uid],
        |r| {
            Ok(CurrentUser {
                id: r.get(0)?,
                username: r.get(1)?,
                is_admin: r.get(2)?,
                to_review: r.get(3)?,
            })
        },
    )
    .ok()
}

/// Hachage Argon2 d'un mot de passe (utilisé par l'inscription et
/// l'administration).
pub fn hash_password(password: &str) -> Option<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .ok()
        .map(|h| h.to_string())
}

fn session_cookie(token: String) -> Cookie<'static> {
    let mut b = Cookie::build((SESSION_COOKIE, token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .max_age(time::Duration::days(SESSION_DAYS));
    // En production (derrière TLS), définir COOKIE_SECURE=1 dans le service.
    if std::env::var("COOKIE_SECURE").is_ok() {
        b = b.secure(true);
    }
    b.build()
}

/// Ouvre une session pour `uid` et pose son cookie avant de rediriger.
fn start_session(
    conn: &Connection,
    jar: SignedCookieJar,
    uid: i64,
    next: &Option<String>,
) -> Option<Response> {
    let token = create_session(conn, uid).ok()?;
    Some((jar.add(session_cookie(token)), auth_redirect(next)).into_response())
}

#[derive(Template)]
#[template(path = "auth_form.html")]
pub struct AuthFormTemplate {
    pub user: Option<CurrentUser>,
    pub is_register: bool,
    pub next: Option<String>,
    pub error: Option<String>,
}

/// Page de présentation affichée à la racine quand l'utilisateur n'est pas connecté.
#[derive(Template)]
#[template(path = "landing.html")]
pub struct LandingTemplate {
    pub user: Option<CurrentUser>,
    pub registration_enabled: bool,
}

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
}

pub async fn login_form(Query(q): Query<NextQuery>) -> Response {
    render(&AuthFormTemplate {
        user: None,
        is_register: false,
        next: q.next,
        error: None,
    })
}

pub async fn register_form(Query(q): Query<NextQuery>) -> Response {
    render(&AuthFormTemplate {
        user: None,
        is_register: true,
        next: q.next,
        error: None,
    })
}

/// Cible de redirection locale uniquement (pas d'open redirect) : un chemin
/// absolu simple. Refusés : `//hote` (URL relative au schéma), tout `\`
/// (que les navigateurs traitent comme `/`, d'où `/\hote`) et tout caractère
/// de contrôle (les navigateurs retirent TAB/LF/CR des URL : `/\t/hote`
/// deviendrait `//hote`).
fn is_local_path(n: &str) -> bool {
    n.starts_with('/')
        && !n.starts_with("//")
        && !n.chars().any(|c| c == '\\' || c.is_control())
}

fn auth_redirect(next: &Option<String>) -> Response {
    match next {
        Some(n) if is_local_path(n) => Redirect::to(n),
        _ => Redirect::to("/"),
    }
    .into_response()
}

#[derive(Deserialize)]
pub struct RegisterForm {
    username: String,
    email: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

pub async fn register(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Form(f): Form<RegisterForm>,
) -> Response {
    let username = f.username.trim().to_string();
    let email = f.email.trim().to_string();
    let fail = |msg: &str| {
        render(&AuthFormTemplate {
            user: None,
            is_register: true,
            next: f.next.clone(),
            error: Some(msg.to_string()),
        })
    };
    if username.len() < 3 || username.len() > 32 {
        return fail("Username must be 3 to 32 characters long.");
    }
    if !email.contains('@') {
        return fail("Invalid e-mail address.");
    }
    if f.password.len() < 8 {
        return fail("Password must be at least 8 characters long.");
    }
    let hash = match hash_password(&f.password) {
        Some(h) => h,
        None => return fail("Internal error."),
    };
    let conn = match state.db.get() {
        Ok(c) => c,
        Err(_) => return fail("Internal error."),
    };
    match conn.execute(
        "INSERT INTO users (username, email, pass_hash) VALUES (?1, ?2, ?3)",
        rusqlite::params![username, email, hash],
    ) {
        Ok(_) => start_session(&conn, jar, conn.last_insert_rowid(), &f.next)
            .unwrap_or_else(|| fail("Internal error.")),
        Err(_) => fail("This username or e-mail is already taken."),
    }
}

#[derive(Deserialize)]
pub struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

pub async fn login(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Form(f): Form<LoginForm>,
) -> Response {
    let fail = || {
        render(&AuthFormTemplate {
            user: None,
            is_register: false,
            next: f.next.clone(),
            error: Some("Invalid credentials.".to_string()),
        })
    };
    let conn = match state.db.get() {
        Ok(c) => c,
        Err(_) => return fail(),
    };
    let row: Result<(i64, String), _> = conn.query_row(
        "SELECT id, pass_hash FROM users WHERE username = ?1 OR email = ?1",
        [f.username.trim()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    );
    let (uid, hash) = match row {
        Ok(v) => v,
        Err(_) => return fail(),
    };
    let parsed = match PasswordHash::new(&hash) {
        Ok(p) => p,
        Err(_) => return fail(),
    };
    if Argon2::default()
        .verify_password(f.password.as_bytes(), &parsed)
        .is_err()
    {
        return fail();
    }
    start_session(&conn, jar, uid, &f.next).unwrap_or_else(fail)
}

/// Déconnexion : la session est supprimée côté serveur (le cookie, même
/// conservé, ne vaut plus rien), puis le cookie est effacé.
pub async fn logout(State(state): State<AppState>, jar: SignedCookieJar) -> Response {
    if let (Some(token), Ok(conn)) = (session_token(&jar), state.db.get()) {
        let _ = conn.execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            [hash_session_token(&token)],
        );
    }
    let jar = jar.remove(Cookie::from(SESSION_COOKIE)).remove(Cookie::from("uid"));
    (jar, Redirect::to("/login")).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_paths_are_accepted_as_redirect_targets() {
        assert!(is_local_path("/dashboard"));
        assert!(is_local_path("/tasks/new?project=3"));
        assert!(!is_local_path("//evil.com"));
        assert!(!is_local_path("/\\evil.com"));
        assert!(!is_local_path("https://evil.com"));
        assert!(!is_local_path(""));
    }

    #[test]
    fn control_chars_and_backslashes_are_rejected_in_redirect_targets() {
        // `next` arrive décodé : `/%09/evil.com` devient `/\t/evil.com`.
        assert!(!is_local_path("/\t/evil.com"));
        assert!(!is_local_path("/\n/evil.com"));
        assert!(!is_local_path("/\r/evil.com"));
        assert!(!is_local_path("/\t\n/evil.com"));
        assert!(!is_local_path("/\u{7f}/evil.com"));
        assert!(!is_local_path("/\u{85}/evil.com"));
        assert!(!is_local_path("/\\\\evil.com"));
        assert!(!is_local_path("/a\\..\\evil.com"));
        assert!(!is_local_path("//evil.com"));
        assert!(is_local_path("/tasks/3/edit?x=1"));
    }

    #[test]
    fn percent_encoded_attacks_in_next_are_rejected_after_decoding() {
        #[derive(Deserialize)]
        struct Q {
            next: String,
        }
        let next = |uri: &str| {
            axum::extract::Query::<Q>::try_from_uri(&uri.parse().unwrap())
                .unwrap()
                .0
                .next
        };
        assert!(!is_local_path(&next("/login?next=/%09/evil.com")));
        assert!(!is_local_path(&next("/login?next=/%0A/evil.com")));
        assert!(!is_local_path(&next("/login?next=/%5Cevil.com")));
        assert!(is_local_path(&next("/login?next=/tasks/3/edit%3Fx%3D1")));
    }

    fn setup() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        crate::db::init_app_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO users (username, email, pass_hash) VALUES ('a', 'a@x', 'h'), ('b', 'b@x', 'h');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn sessions_are_random_hashed_and_bound_to_their_user() {
        let conn = setup();
        let t1 = create_session(&conn, 1).unwrap();
        let t2 = create_session(&conn, 1).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(t1.len(), 64);
        assert_eq!(session_user(&conn, &t1), Some(1));
        assert_eq!(session_user(&conn, &t2), Some(1));
        assert_eq!(session_user(&conn, "forged"), None);
        // Seul le hachage est stocké.
        let stored: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions WHERE token_hash = ?1", [&t1], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 0);
    }

    #[test]
    fn sessions_expire() {
        let conn = setup();
        let t = create_session(&conn, 1).unwrap();
        let expires: String = conn
            .query_row("SELECT expires_at FROM sessions", [], |r| r.get(0))
            .unwrap();
        let expected: String = conn
            .query_row("SELECT datetime('now', ?1)", [format!("+{SESSION_DAYS} days")], |r| r.get(0))
            .unwrap();
        assert!(expires <= expected && expires > "2000".to_string());
        conn.execute("UPDATE sessions SET expires_at = datetime('now', '-1 second')", []).unwrap();
        assert_eq!(session_user(&conn, &t), None);
        // Purge des sessions expirées à la création suivante.
        create_session(&conn, 2).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn password_change_revokes_the_sessions_of_the_account_only() {
        let conn = setup();
        let a1 = create_session(&conn, 1).unwrap();
        let a2 = create_session(&conn, 1).unwrap();
        let b = create_session(&conn, 2).unwrap();
        // L'administrateur change son propre mot de passe : il garde sa session.
        assert_eq!(revoke_sessions(&conn, 1, Some(&a2)).unwrap(), 1);
        assert_eq!(session_user(&conn, &a1), None);
        assert_eq!(session_user(&conn, &a2), Some(1));
        assert_eq!(revoke_sessions(&conn, 1, None).unwrap(), 1);
        assert_eq!(session_user(&conn, &a2), None);
        assert_eq!(session_user(&conn, &b), Some(2));
    }

    #[test]
    fn a_deleted_account_session_never_opens_another_account() {
        let conn = setup();
        let b = create_session(&conn, 2).unwrap();
        conn.execute("DELETE FROM users WHERE id = 2", []).unwrap();
        assert_eq!(session_user(&conn, &b), None);
        // Le compte suivant ne réutilise pas l'id 2 (le plus grand).
        conn.execute("INSERT INTO users (username, email, pass_hash) VALUES ('c', 'c@x', 'h')", [])
            .unwrap();
        assert_eq!(conn.last_insert_rowid(), 3);
        assert_eq!(session_user(&conn, &b), None);
    }
}
