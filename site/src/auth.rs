use crate::web::render;
use crate::AppState;
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use askama::Template;
use crate::login_limit;
use axum::{
    extract::{ConnectInfo, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use axum_extra::extract::cookie::{Cookie, Key, SameSite, SignedCookieJar};
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::OnceLock;

#[derive(Clone)]
pub struct CurrentUser {
    pub id: i64,
    pub username: String,
    pub is_admin: bool,
    /// Tâches en attente de revue (badge de la navigation).
    pub to_review: i64,
    /// Questions d'agents en attente d'une réponse (badge de la navigation).
    pub to_answer: i64,
    /// Jeton CSRF de la session (champ `_csrf` des formulaires, en-tête
    /// `X-CSRF-Token` des requêtes fetch/htmx ; voir csrf.rs).
    pub csrf: String,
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
pub fn session_user(conn: &Connection, token: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT user_id FROM sessions WHERE token_hash = ?1 AND expires_at > datetime('now')",
        [hash_session_token(token)],
        |r| r.get(0),
    )
    .optional()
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
/// exister côté serveur et ne pas avoir expiré. Une erreur de pool ou de
/// base est journalisée (la requête est alors traitée comme anonyme).
pub fn current_user(state: &AppState, jar: &SignedCookieJar) -> Option<CurrentUser> {
    let token = session_token(jar)?;
    let conn = match state.db.get() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[tikedenn] current_user: database pool error: {e}");
            return None;
        }
    };
    match load_current_user(&conn, &state.key, &token) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[tikedenn] current_user: database error: {e}");
            None
        }
    }
}

fn load_current_user(conn: &Connection, key: &Key, token: &str) -> rusqlite::Result<Option<CurrentUser>> {
    let Some(uid) = session_user(conn, token)? else {
        return Ok(None);
    };
    let csrf = crate::csrf::token(key, token);
    conn.query_row(
        &format!(
            "SELECT id, username, is_admin, (SELECT COUNT(*) FROM tasks WHERE status = 'review'), ({})
             FROM users WHERE id = ?1",
            crate::workflow::AWAITING_ANSWER_SQL
        ),
        [uid],
        |r| {
            Ok(CurrentUser {
                id: r.get(0)?,
                username: r.get(1)?,
                is_admin: r.get(2)?,
                to_review: r.get(3)?,
                to_answer: r.get(4)?,
                csrf,
            })
        },
    )
    .optional()
}

/// Hachage Argon2 d'un mot de passe, synchrone : coûteux en CPU (et ~19 Mio
/// de mémoire), à n'appeler hors de la boucle async que via
/// [`hash_password`] (seule exception : le compte admin créé au démarrage).
pub fn hash_password_sync(password: &str) -> Option<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .ok()
        .map(|h| h.to_string())
}

/// Vérification Argon2 synchrone (même remarque que [`hash_password_sync`]).
fn verify_password_sync(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
}

/// Borne le nombre de calculs Argon2 simultanés (CPU et mémoire) : sans elle,
/// une rafale de requêtes occuperait tout le pool `spawn_blocking`.
fn argon2_permits() -> &'static tokio::sync::Semaphore {
    static SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SEM.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(2, |n| n.get());
        tokio::sync::Semaphore::new(n)
    })
}

/// Exécute un calcul Argon2 sur le pool de threads bloquants, sans bloquer
/// un worker tokio. `None` si la tâche a paniqué.
async fn run_argon2<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let _permit = argon2_permits().acquire().await.ok()?;
    tokio::task::spawn_blocking(f).await.ok()
}

/// Hachage Argon2 d'un mot de passe (inscription, administration), hors de la
/// boucle async.
pub async fn hash_password(password: &str) -> Option<String> {
    let password = password.to_string();
    run_argon2(move || hash_password_sync(&password)).await.flatten()
}

/// Vérifie `password` contre le hachage `hash`, hors de la boucle async.
/// Sans hachage (compte inconnu), un hachage factice est vérifié pour que la
/// réponse prenne le même temps, et le résultat est toujours faux.
pub async fn verify_password(password: &str, hash: Option<String>) -> bool {
    let password = password.to_string();
    run_argon2(move || match hash {
        Some(h) => verify_password_sync(&password, &h),
        None => {
            verify_password_sync(&password, dummy_hash());
            false
        }
    })
    .await
    .unwrap_or(false)
}

/// Hachage factice vérifié quand l'identifiant ne correspond à aucun compte
/// (pas d'énumération des comptes par le temps de réponse). Calculé une fois,
/// depuis un thread bloquant.
fn dummy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash_password_sync("tikedenn-dummy-password").unwrap_or_default())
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
pub fn is_local_path(n: &str) -> bool {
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

/// Nom d'utilisateur valide : 3 à 32 caractères ASCII alphanumériques ou
/// `.`, `_`, `-`. Pas de `/` (le claimer d'un agent est « utilisateur/token » :
/// un humain « olivier/claude » se confondrait avec l'agent `claude`
/// d'`olivier`), ni de `@` (le login accepte nom ou e-mail).
pub fn is_valid_username(n: &str) -> bool {
    (3..=32).contains(&n.chars().count())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Signale au démarrage les comptes existants dont le nom n'est plus
/// conforme : ils continuent de fonctionner, mais l'admin doit le savoir.
pub fn warn_invalid_usernames(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT username FROM users ORDER BY id")?;
    let bad: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(Result::ok)
        .filter(|n| !is_valid_username(n))
        .collect();
    for n in &bad {
        eprintln!(
            "[tikedenn] Warning: username {n:?} does not follow the naming rules \
             (3-32 chars among letters, digits, '.', '_', '-'); \
             the account still works but its identity may be ambiguous in task logs."
        );
    }
    Ok(bad)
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
    if !is_valid_username(&username) {
        return fail(
            "Username must be 3 to 32 characters long, using only letters, digits, '.', '_' or '-'.",
        );
    }
    if !email.contains('@') {
        return fail("Invalid e-mail address.");
    }
    if f.password.len() < 8 {
        return fail("Password must be at least 8 characters long.");
    }
    let hash = match hash_password(&f.password).await {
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    jar: SignedCookieJar,
    Form(f): Form<LoginForm>,
) -> Response {
    let fail = |msg: &str| {
        render(&AuthFormTemplate {
            user: None,
            is_register: false,
            next: f.next.clone(),
            error: Some(msg.to_string()),
        })
    };
    let invalid = || fail("Invalid credentials.");
    let conn = match state.db.get() {
        Ok(c) => c,
        Err(_) => return invalid(),
    };
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, pass_hash FROM users WHERE username = ?1 OR email = ?1",
            [f.username.trim()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let keys = [
        login_limit::Key::Ip(login_limit::client_ip(peer, &headers)),
        login_limit::account_key(row.as_ref().map(|r| r.0), &f.username),
    ];
    // Bloqué : refus immédiat, sans calcul Argon2.
    if state.login_limiter.is_locked(&keys) {
        return fail(login_limit::LOCKED_MESSAGE);
    }
    // La connexion au pool est rendue pendant le calcul Argon2.
    drop(conn);
    let ok = verify_password(&f.password, row.as_ref().map(|r| r.1.clone())).await;
    let uid = match row {
        Some((uid, _)) if ok => uid,
        _ => {
            state.login_limiter.record_failure(&keys);
            return invalid();
        }
    };
    state.login_limiter.record_success(uid);
    let conn = match state.db.get() {
        Ok(c) => c,
        Err(_) => return invalid(),
    };
    start_session(&conn, jar, uid, &f.next).unwrap_or_else(invalid)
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
    fn usernames_are_restricted_to_a_safe_charset() {
        assert!(is_valid_username("olivier"));
        assert!(is_valid_username("o.le-guyader_2"));
        assert!(!is_valid_username("olivier/claude"));
        assert!(!is_valid_username("o@x"));
        assert!(!is_valid_username("a b"));
        assert!(!is_valid_username("ab"));
        assert!(is_valid_username(&"a".repeat(32)));
        assert!(!is_valid_username(&"a".repeat(33)));
        // Longueur en caractères : 11 caractères mais 22 octets, refusé pour
        // son jeu de caractères, pas pour sa longueur.
        assert!(!is_valid_username("ééééééééééé"));
        assert!(!is_valid_username("ééé"));
    }

    #[test]
    fn non_conforming_existing_accounts_are_reported_not_broken() {
        let conn = setup();
        conn.execute(
            "INSERT INTO users (username, email, pass_hash) VALUES ('olivier/claude', 'oc@x', 'h')",
            [],
        )
        .unwrap();
        // 'a' et 'b' (trop courts) et 'olivier/claude' sont signalés.
        assert_eq!(
            warn_invalid_usernames(&conn).unwrap(),
            vec!["a".to_string(), "b".into(), "olivier/claude".into()]
        );
        let still_there: i64 = conn
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .unwrap();
        assert_eq!(still_there, 3);
    }

    #[test]
    fn sessions_are_random_hashed_and_bound_to_their_user() {
        let conn = setup();
        let t1 = create_session(&conn, 1).unwrap();
        let t2 = create_session(&conn, 1).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(t1.len(), 64);
        assert_eq!(session_user(&conn, &t1).unwrap(), Some(1));
        assert_eq!(session_user(&conn, &t2).unwrap(), Some(1));
        assert_eq!(session_user(&conn, "forged").unwrap(), None);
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
        assert!(expires <= expected && expires.as_str() > "2000");
        conn.execute("UPDATE sessions SET expires_at = datetime('now', '-1 second')", []).unwrap();
        assert_eq!(session_user(&conn, &t).unwrap(), None);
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
        assert_eq!(session_user(&conn, &a1).unwrap(), None);
        assert_eq!(session_user(&conn, &a2).unwrap(), Some(1));
        assert_eq!(revoke_sessions(&conn, 1, None).unwrap(), 1);
        assert_eq!(session_user(&conn, &a2).unwrap(), None);
        assert_eq!(session_user(&conn, &b).unwrap(), Some(2));
    }

    #[tokio::test]
    async fn argon2_hash_and_verify_run_off_the_async_loop() {
        let h = hash_password("correct horse").await.unwrap();
        assert!(verify_password("correct horse", Some(h.clone())).await);
        assert!(!verify_password("wrong", Some(h)).await);
        assert!(!verify_password("x", Some("not a hash".into())).await);
        // Compte inconnu : toujours faux, même avec le mot de passe factice.
        assert!(!verify_password("tikedenn-dummy-password", None).await);
    }

    #[test]
    fn a_deleted_account_session_never_opens_another_account() {
        let conn = setup();
        let b = create_session(&conn, 2).unwrap();
        conn.execute("DELETE FROM users WHERE id = 2", []).unwrap();
        assert_eq!(session_user(&conn, &b).unwrap(), None);
        // Le compte suivant ne réutilise pas l'id 2 (le plus grand).
        conn.execute("INSERT INTO users (username, email, pass_hash) VALUES ('c', 'c@x', 'h')", [])
            .unwrap();
        assert_eq!(conn.last_insert_rowid(), 3);
        assert_eq!(session_user(&conn, &b).unwrap(), None);
    }
}
