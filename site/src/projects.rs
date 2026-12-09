//! Projets : nom + dépôt git, partagés par tous les utilisateurs. Chaque
//! utilisateur peut y associer son propre token git (table `project_tokens`).

use crate::auth::CurrentUser;
use crate::tasks::is_safe_branch;
use crate::web::{redirect_with_error, render, AppResult};
use crate::AppState;
use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

pub struct ProjectRow {
    pub id: i64,
    pub name: String,
    pub git_repo: String,
    /// Branche de base des diffs et des déploiements (vide = main, sinon master).
    pub default_branch: String,
    /// Nom du projet pour `publish <nom>` (vide = pas de publication).
    pub publish_name: String,
    /// Agent du worker ('' = défaut, claude, pi, none = humains seulement).
    pub agent: String,
    /// Dossier des specs dans le dépôt ('' = `specs`).
    pub spec_dir: String,
    /// Token optionnel (dépôt privé en https) de l'utilisateur courant ;
    /// jamais affiché dans l'UI.
    pub token: String,
}

impl ProjectRow {
    /// Vue JSON (API) : sans le token.
    pub fn to_api(&self) -> tikedenn_common::api::Project {
        tikedenn_common::api::Project {
            id: self.id,
            name: self.name.clone(),
            git_repo: self.git_repo.clone(),
            default_branch: self.default_branch.clone(),
            publish_name: self.publish_name.clone(),
            agent: self.agent.clone(),
            spec_dir: self.spec_dir.clone(),
        }
    }
}

/// Tous les projets (partagés : pas de filtre par utilisateur), avec le
/// token de l'utilisateur courant.
pub fn fetch_projects(conn: &Connection, user_id: i64) -> rusqlite::Result<Vec<ProjectRow>> {
    conn.prepare(
        "SELECT p.id, p.name, p.git_repo, p.default_branch, p.publish_name,
                COALESCE((SELECT t.token FROM project_tokens t WHERE t.project_id = p.id AND t.user_id = ?1), ''),
                p.agent, p.spec_dir
         FROM projects p ORDER BY p.name COLLATE NOCASE",
    )?
    .query_map([user_id], |r| {
        Ok(ProjectRow {
            id: r.get(0)?,
            name: r.get(1)?,
            git_repo: r.get(2)?,
            default_branch: r.get(3)?,
            publish_name: r.get(4)?,
            token: r.get(5)?,
            agent: r.get(6)?,
            spec_dir: r.get(7)?,
        })
    })?
    .collect()
}

/// Token git de l'utilisateur pour un projet ('' s'il n'en a pas).
pub fn user_token(conn: &Connection, project_id: i64, user_id: i64) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT token FROM project_tokens WHERE project_id = ?1 AND user_id = ?2",
        [project_id, user_id],
        |r| r.get(0),
    )
    .optional()
    .map(Option::unwrap_or_default)
}

/// Projet désigné par son id ou son nom (API, CLI des agents).
pub fn find_project<'a>(projects: &'a [ProjectRow], key: &str) -> Option<&'a ProjectRow> {
    let key = key.trim();
    match key.parse::<i64>() {
        Ok(id) => projects.iter().find(|p| p.id == id),
        Err(_) => projects.iter().find(|p| p.name.eq_ignore_ascii_case(key)),
    }
}

/// Renvoie vrai si l'URL est sûre pour un attribut `href` :
/// uniquement http(s)://, ssh:// ou la forme scp `git@…`.
pub fn is_safe_repo_url(url: &str) -> bool {
    is_http_url(url) || {
        let l = url.trim().to_ascii_lowercase();
        l.starts_with("ssh://") || l.starts_with("git@")
    }
}

/// Message affiché quand l'URL ssh d'un projet ne peut pas servir au fetch
/// (diff, revue) : git2 est compilé sans ssh.
pub const SSH_URL_UNSUPPORTED: &str = "The diff needs an https:// repository URL: ssh URLs are only \
     converted automatically for known hosts (GitHub, GitLab, Bitbucket, Codeberg). \
     Set the project's git repository to its https:// URL.";

/// Hébergeurs dont l'URL ssh a un équivalent https connu
/// (`git@hôte:chemin` ⇔ `https://hôte/chemin`), alias ssh compris.
const KNOWN_SSH_HOSTS: &[(&str, &str)] = &[
    ("github.com", "github.com"),
    ("ssh.github.com", "github.com"),
    ("gitlab.com", "gitlab.com"),
    ("altssh.gitlab.com", "gitlab.com"),
    ("bitbucket.org", "bitbucket.org"),
    ("altssh.bitbucket.org", "bitbucket.org"),
    ("codeberg.org", "codeberg.org"),
];

/// URL à utiliser pour le fetch (diff, revue) : git2 n'est compilé qu'avec
/// le transport https, donc une URL ssh (`ssh://…` ou `git@hôte:chemin`)
/// d'un hébergeur connu est convertie en https ; les autres URL ssh sont
/// refusées avec un message explicite (`SSH_URL_UNSUPPORTED`).
pub fn fetch_url(url: &str) -> Result<String, &'static str> {
    let url = url.trim();
    if is_http_url(url) {
        return Ok(url.to_string());
    }
    let path = match url.find("://") {
        Some(i) if url[..i].eq_ignore_ascii_case("ssh") => {
            let rest = &url[i + 3..];
            rest.find('/').map(|j| &rest[j + 1..])
        }
        Some(_) => None,
        // Forme scp `[user@]hôte:chemin` (pas d'IPv6 : aucun hébergeur connu).
        None if !url.contains('[') => url.split_once(':').map(|(_, p)| p),
        None => None,
    };
    let host = crate::repo_guard::repo_host(url).map(|(h, _)| h);
    let https_host = host.and_then(|h| KNOWN_SSH_HOSTS.iter().find(|(k, _)| *k == h).map(|(_, v)| *v));
    let path = path.map(|p| p.trim_start_matches('/')).filter(|p| {
        !p.is_empty()
            && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
            && !p.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    });
    match (https_host, path) {
        (Some(h), Some(p)) => Ok(format!("https://{h}/{p}")),
        _ => Err(SSH_URL_UNSUPPORTED),
    }
}

/// URL http(s) (lien cliquable, fetch anonyme).
pub fn is_http_url(url: &str) -> bool {
    let l = url.trim().to_ascii_lowercase();
    l.starts_with("http://") || is_https_url(&l)
}

/// URL https : la seule sur laquelle le token de l'utilisateur est envoyé
/// (basic auth) — jamais en clair sur http://.
pub fn is_https_url(url: &str) -> bool {
    url.trim().to_ascii_lowercase().starts_with("https://")
}

pub struct ProjectItemRow {
    pub id: i64,
    pub name: String,
    pub git_repo: String,
    pub default_branch: String,
    pub publish_name: String,
    pub agent: String,
    pub spec_dir: String,
    pub tasks: i64,
    /// Un token est configuré pour ce dépôt par l'utilisateur courant
    /// (indicateur, jamais affiché en clair).
    pub has_token: bool,
}

impl ProjectItemRow {
    pub fn is_agent(&self, a: &&str) -> bool {
        self.agent == *a
    }

    /// Badge de la carte : agent choisi (vide = défaut du worker, pas de badge).
    pub fn agent_badge(&self) -> &'static str {
        match self.agent.as_str() {
            "claude" => "🤖 Claude Code",
            "pi" => "🤖 pi",
            "none" => "👤 humans only",
            _ => "",
        }
    }

    /// Renvoie vrai si l'URL peut être rendue en <a href> (sinon texte brut).
    pub fn git_repo_is_link(&self) -> bool {
        is_safe_repo_url(&self.git_repo)
    }
}

/// Choix de l'agent d'un projet (valeur, libellé).
pub const AGENT_CHOICES: &[(&str, &str)] = &[
    ("", "Worker default"),
    ("claude", "Claude Code"),
    ("pi", "pi"),
    ("none", "None (humans only)"),
];

#[derive(Template)]
#[template(path = "projects.html")]
pub struct ProjectsTemplate {
    pub user: Option<CurrentUser>,
    pub projects: Vec<ProjectItemRow>,
    pub agents: &'static [(&'static str, &'static str)],
    pub error: Option<String>,
}

#[derive(Deserialize)]
pub struct ProjectsQuery {
    error: Option<String>,
}

/// Page de gestion des projets (nom + dépôt git).
pub async fn projects_page(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<ProjectsQuery>,
) -> AppResult {
    let conn = state.conn()?;
    let projects = conn
        .prepare(
            "SELECT p.id, p.name, p.git_repo, p.default_branch, p.publish_name,
                    (SELECT COUNT(*) FROM tasks t WHERE t.project_id = p.id),
                    (EXISTS (SELECT 1 FROM project_tokens t
                             WHERE t.project_id = p.id AND t.user_id = ?1)),
                    p.agent, p.spec_dir
             FROM projects p ORDER BY p.name COLLATE NOCASE",
        )?
        .query_map([user.id], |r| {
            Ok(ProjectItemRow {
                id: r.get(0)?,
                name: r.get(1)?,
                git_repo: r.get(2)?,
                default_branch: r.get(3)?,
                publish_name: r.get(4)?,
                tasks: r.get(5)?,
                has_token: r.get(6)?,
                agent: r.get(7)?,
                spec_dir: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(render(&ProjectsTemplate {
        user: Some(user),
        projects,
        agents: AGENT_CHOICES,
        error: q.error,
    }))
}

#[derive(Deserialize)]
pub struct ProjectForm {
    name: String,
    #[serde(default)]
    git_repo: String,
    #[serde(default)]
    git_token: String,
    #[serde(default)]
    default_branch: String,
    #[serde(default)]
    publish_name: String,
    #[serde(default)]
    agent: String,
    #[serde(default)]
    spec_dir: String,
}

/// Champs du projet hors nom, dépôt et token, validés.
struct ProjectExtras<'a> {
    branch: &'a str,
    publish: &'a str,
    agent: &'a str,
    spec_dir: &'a str,
}

impl ProjectForm {
    /// Champs nettoyés (nom, dépôt, token).
    fn trimmed(&self) -> (&str, &str, &str) {
        (self.name.trim(), self.git_repo.trim(), self.git_token.trim())
    }

    /// Branche de base, nom de publication, agent et dossier des specs, validés.
    fn extras(&self) -> Result<ProjectExtras<'_>, &'static str> {
        let agent = self.agent.trim();
        if !tikedenn_common::is_valid_project_agent(agent) {
            return Err("Unknown agent.");
        }
        let branch = self.default_branch.trim();
        if !branch.is_empty() && !is_safe_branch(branch) {
            return Err("Invalid default branch name.");
        }
        let publish = self.publish_name.trim();
        if !tikedenn_common::is_valid_publish_name(publish) {
            return Err("Publish name: letters, digits, '-', '_' or '.' only, not starting with '-'.");
        }
        let spec_dir = self.spec_dir.trim().trim_matches('/');
        if !tikedenn_common::is_valid_repo_path(spec_dir) {
            return Err("Specs folder: a folder of the repository such as specs or docs/specs.");
        }
        Ok(ProjectExtras { branch, publish, agent, spec_dir })
    }
}

/// Valide nom, dépôt et token d'un projet ; renvoie le message d'erreur (UI) sinon.
/// La longueur est comptée en caractères, comme le `maxlength` du formulaire.
fn validate_project(name: &str, repo: &str, token: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.chars().count() > 64 {
        return Err("Project name must be 1 to 64 characters.");
    }
    if !repo.is_empty() && !is_safe_repo_url(repo) {
        return Err("Git repo must start with http(s)://, ssh:// or git@.");
    }
    if !repo.is_empty() && crate::repo_guard::repo_host(repo).is_none() {
        return Err("Invalid git repo URL (no host).");
    }
    if !token.is_empty() && !repo.is_empty() && !is_https_url(repo) {
        return Err("A git token can only be used with an https:// repository.");
    }
    // Token : au plus 256 caractères ASCII imprimables (pas d'espace, pas de retour
    // à la ligne), sinon il serait ambigu en base / dans les en-têtes http.
    if !token.is_empty() && (token.len() > 256 || !token.chars().all(|c| c.is_ascii_graphic())) {
        return Err("Git token must be 1 to 256 printable ASCII characters.");
    }
    Ok(())
}

/// Refuse (SSRF) un dépôt dont l'hôte se résout vers une adresse interne
/// (loopback, réseau privé, link-local…). Revérifié au fetch.
async fn check_repo_target(repo: &str) -> Result<(), String> {
    if repo.is_empty() {
        return Ok(());
    }
    crate::repo_guard::check_repo_host(repo).await
}

/// Message d'erreur (UI) pour un échec d'écriture d'un projet, ou `Err` si
/// l'erreur n'est pas due à la saisie.
fn project_write_error(e: rusqlite::Error) -> AppResult<&'static str> {
    match e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::ConstraintViolation => {
            Ok("A project with this name already exists.")
        }
        e => Err(e.into()),
    }
}

fn projects_error(msg: &str) -> Response {
    redirect_with_error("/projects", Some(msg))
}

/// Enregistre le token de l'utilisateur pour le projet ; un token vide
/// conserve celui déjà stocké (l'UI ne le ré-affiche jamais).
fn save_token(conn: &Connection, project_id: i64, user_id: i64, token: &str) -> rusqlite::Result<()> {
    if !token.is_empty() {
        conn.execute(
            "INSERT OR REPLACE INTO project_tokens (project_id, user_id, token) VALUES (?1, ?2, ?3)",
            rusqlite::params![project_id, user_id, token],
        )?;
    }
    Ok(())
}

/// Crée un projet (partagé par tous les utilisateurs) avec, si fourni, le
/// token de l'utilisateur courant.
pub async fn create_project(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Form(f): Form<ProjectForm>,
) -> AppResult {
    let (name, repo, token) = f.trimmed();
    let extras = validate_project(name, repo, token).and_then(|_| f.extras());
    let ProjectExtras { branch, publish, agent, spec_dir } = match extras {
        Ok(e) => e,
        Err(msg) => return Ok(projects_error(msg)),
    };
    if let Err(msg) = check_repo_target(repo).await {
        return Ok(projects_error(&msg));
    }
    let conn = state.conn()?;
    if let Err(e) = conn.execute(
        "INSERT INTO projects (name, git_repo, default_branch, publish_name, agent, spec_dir)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![name, repo, branch, publish, agent, spec_dir],
    ) {
        return Ok(projects_error(project_write_error(e)?));
    }
    save_token(&conn, conn.last_insert_rowid(), user.id, token)?;
    Ok(Redirect::to("/projects").into_response())
}

/// Met à jour un projet (nom, dépôt git) et le token de l'appelant.
pub async fn update_project(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<ProjectForm>,
) -> AppResult {
    let (name, repo, token) = f.trimmed();
    let extras = validate_project(name, repo, token).and_then(|_| f.extras());
    let ProjectExtras { branch, publish, agent, spec_dir } = match extras {
        Ok(e) => e,
        Err(msg) => return Ok(projects_error(msg)),
    };
    if let Err(msg) = check_repo_target(repo).await {
        return Ok(projects_error(&msg));
    }
    let conn = state.conn()?;
    match conn.execute(
        "UPDATE projects SET name = ?1, git_repo = ?2, default_branch = ?3, publish_name = ?4, agent = ?5,
                spec_dir = ?7
         WHERE id = ?6",
        rusqlite::params![name, repo, branch, publish, agent, id, spec_dir],
    ) {
        Err(e) => return Ok(projects_error(project_write_error(e)?)),
        // Projet inexistant : ne pas créer de token orphelin (FK).
        Ok(0) => return Ok(Redirect::to("/projects").into_response()),
        Ok(_) => {}
    }
    save_token(&conn, id, user.id, token)?;
    Ok(Redirect::to("/projects").into_response())
}

/// Supprime un projet : les tâches de tous les utilisateurs qui y
/// référençaient sont conservées sans projet, les tokens supprimés (FK).
pub async fn delete_project(State(state): State<AppState>, Path(id): Path<i64>) -> AppResult {
    state.conn()?.execute("DELETE FROM projects WHERE id = ?1", [id])?;
    Ok(Redirect::to("/projects").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_urls() {
        for ok in ["https://github.com/a/b", "HTTP://x", "ssh://git@x/y", "git@github.com:a/b"] {
            assert!(is_safe_repo_url(ok), "{ok}");
        }
        for bad in ["javascript:alert(1)", "file:///etc", "/local/path", ""] {
            assert!(!is_safe_repo_url(bad), "{bad}");
        }
        assert!(!is_http_url("git@github.com:a/b"));
        assert!(is_https_url(" HTTPS://x/y"));
        assert!(!is_https_url("http://x/y"));
    }

    #[test]
    fn fetch_urls() {
        let ok = |u: &str| fetch_url(u).unwrap();
        assert_eq!(ok(" https://github.com/a/b.git "), "https://github.com/a/b.git");
        assert_eq!(ok("http://x/y"), "http://x/y");
        assert_eq!(ok("git@github.com:smallbard/tikedenn.git"), "https://github.com/smallbard/tikedenn.git");
        assert_eq!(ok("ssh://git@github.com/a/b.git"), "https://github.com/a/b.git");
        assert_eq!(ok("ssh://git@ssh.github.com:443/a/b"), "https://github.com/a/b");
        assert_eq!(ok("git@GitLab.com:group/sub/proj.git"), "https://gitlab.com/group/sub/proj.git");
        assert_eq!(ok("SSH://git@codeberg.org/a/b"), "https://codeberg.org/a/b");
        assert_eq!(ok("git@bitbucket.org:/a/b.git"), "https://bitbucket.org/a/b.git");
        for bad in [
            "git@git.example.com:a/b.git",
            "ssh://git@host.tld:2222/x",
            "git@github.com:",
            "ssh://git@github.com",
            "git@github.com:a/../b",
            "git@github.com:a//b",
            "git@github.com:a/b?x=1",
            "git@github.com:a/b#c",
            "git@[::1]:a/b",
            "file:///etc",
        ] {
            assert_eq!(fetch_url(bad), Err(SSH_URL_UNSUPPORTED), "{bad}");
        }
    }

    #[test]
    fn publish_name_validation() {
        let form = |publish: &str| ProjectForm {
            name: "P".into(),
            git_repo: String::new(),
            git_token: String::new(),
            default_branch: String::new(),
            publish_name: publish.into(),
            agent: String::new(),
            spec_dir: String::new(),
        };
        assert_eq!(form(" site ").extras().unwrap().publish, "site");
        assert_eq!(form("").extras().unwrap().publish, "");
        let dir = |d: &str| ProjectForm { spec_dir: d.into(), ..form("") };
        assert_eq!(dir(" /docs/specs/ ").extras().unwrap().spec_dir, "docs/specs");
        assert!(dir("../x").extras().is_err());
        for bad in ["-x", " --list", "--repo", "a b"] {
            assert!(form(bad).extras().is_err(), "{bad}");
        }
    }

    #[test]
    fn project_validation() {
        assert!(validate_project("P", "", "").is_ok());
        assert!(validate_project("P", "https://x/y", "ghp_abc").is_ok());
        assert!(validate_project("", "", "").is_err());
        assert!(validate_project(&"é".repeat(64), "", "").is_ok());
        assert!(validate_project(&"é".repeat(65), "", "").is_err());
        assert!(validate_project("P", "ftp://x", "").is_err());
        assert!(validate_project("P", "https:///x", "").is_err());
        // Token jamais envoyé hors https.
        assert!(validate_project("P", "http://x/y", "").is_ok());
        assert!(validate_project("P", "http://x/y", "ghp_abc").is_err());
        assert!(validate_project("P", "git@x:a/b", "ghp_abc").is_err());
        assert!(validate_project("P", "", "a b").is_err());
        assert!(validate_project("P", "", &"a".repeat(257)).is_err());
    }
}
