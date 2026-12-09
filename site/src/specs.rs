//! Specs d'un projet (spec-driven) : elles vivent dans le dépôt git du
//! projet (`<spec_dir>/<NNN-nom>/spec.md`, `plan.md`… au format GitHub Spec
//! Kit), Tikedenn ne garde que la référence des tâches (`tasks.spec_ref`).
//! Les pages les lisent dans le clone en cache du diff (fetch à chaque
//! affichage) : liste des specs de la branche de base, puis une spec rendue
//! en Markdown avec ses tâches et la couverture de ses exigences (FR-xxx,
//! SC-xxx, USn citées par les critères des tâches implement).

use crate::auth::CurrentUser;
use crate::git_diff::{self, DiffError};
use crate::projects::{fetch_projects, fetch_url, is_safe_repo_url, ProjectRow};
use crate::tasks::{is_safe_branch, kind_badge};
use crate::web::{render, AppError, AppResult};
use crate::AppState;
use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::Response,
};
use git2::{ObjectType, Repository, Tree};
use rusqlite::Connection;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path as FsPath;
use tikedenn_common::{is_valid_repo_path, requirement_ids, spec_dir_or_default};

/// Taille maximale d'un document de spec lu et rendu.
const MAX_DOC_BYTES: usize = 512 * 1024;
/// Nombre maximal de specs listées.
const MAX_SPECS: usize = 500;

/// Documents d'une spec affichés en premier, dans cet ordre (Spec Kit).
const MAIN_DOCS: [&str; 3] = ["spec.md", "plan.md", "tasks.md"];

/// Une tâche rattachée à une spec.
pub struct SpecTask {
    pub id: i64,
    pub title: String,
    pub status: String,
    pub kind: String,
    /// Exigences citées (titre, description, critères d'acceptation).
    pub requirements: Vec<String>,
}

impl SpecTask {
    pub fn kind_badge(&self) -> &'static str {
        kind_badge(&self.kind)
    }
}

/// Une spec de la liste du projet.
pub struct SpecItem {
    /// Dossier de la spec dans le dépôt (valeur de `spec_ref`).
    pub path: String,
    pub title: String,
    /// Documents présents (spec.md, plan.md…).
    pub files: Vec<String>,
    /// Présente sur la branche de base (sinon : seulement référencée par
    /// des tâches, pas encore mergée).
    pub on_base: bool,
    /// Tâches rattachées par état (état, nombre), dans l'ordre du tableau.
    pub counts: Vec<(String, i64)>,
}

impl SpecItem {
    pub fn url(&self, project_id: &i64) -> String {
        spec_url(*project_id, &self.path)
    }
}

/// Lien vers la page d'une spec.
pub fn spec_url(project_id: i64, path: &str) -> String {
    format!("/projects/{project_id}/specs/view?path={}", crate::util::urlencode(path))
}

/// Un document de la spec, rendu en Markdown (ou listé : sous-dossier,
/// fichier non Markdown ou trop gros).
pub struct SpecDoc {
    pub name: String,
    pub html: Option<String>,
    pub note: String,
}

/// Une exigence de la spec et les tâches implement qui la citent.
pub struct Requirement {
    pub id: String,
    pub tasks: Vec<(i64, String)>,
}

#[derive(Template)]
#[template(path = "specs.html")]
pub struct SpecsTemplate {
    pub user: Option<CurrentUser>,
    pub project: ProjectRow,
    pub spec_dir: String,
    /// Branche de base lue (vide en erreur).
    pub base: String,
    pub specs: Vec<SpecItem>,
    /// Constitution du projet (principes communs à toutes les specs), rendue.
    pub constitution: Option<(String, String)>,
    pub error: Option<String>,
}

#[derive(Template)]
#[template(path = "spec_view.html")]
pub struct SpecViewTemplate {
    pub user: Option<CurrentUser>,
    pub project: ProjectRow,
    pub path: String,
    pub title: String,
    /// D'où vient la spec affichée : branche de base, ou branche d'une tâche
    /// pas encore mergée.
    pub source: String,
    pub merged: bool,
    pub docs: Vec<SpecDoc>,
    pub requirements: Vec<Requirement>,
    pub tasks: Vec<SpecTask>,
    pub error: Option<String>,
}

impl SpecViewTemplate {
    /// Fichiers de la spec qui ne sont pas des documents rendus.
    pub fn has_other_files(&self) -> bool {
        self.docs.iter().any(|d| d.html.is_none())
    }

    pub fn covered(&self) -> usize {
        self.requirements.iter().filter(|r| !r.tasks.is_empty()).count()
    }

    /// Lien de création d'une tâche de ce type, rattachée à la spec.
    pub fn new_task_url(&self, kind: &str) -> String {
        format!(
            "/tasks/new?project={}&kind={kind}&spec={}",
            self.project.id,
            crate::util::urlencode(&self.path)
        )
    }
}

/// Paramètres de lecture du dépôt d'un projet.
struct RepoParams {
    project_id: i64,
    repo_url: String,
    token: String,
    base_pref: String,
}

fn repo_params(project: &ProjectRow) -> Result<RepoParams, DiffError> {
    let repo_url = project.git_repo.trim().to_string();
    if repo_url.is_empty() || !is_safe_repo_url(&repo_url) {
        return Err(DiffError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "The project has no valid git repository: specs live in the project's repository.".into(),
        });
    }
    if let Err(msg) = fetch_url(&repo_url) {
        return Err(DiffError { status: StatusCode::UNPROCESSABLE_ENTITY, message: msg.into() });
    }
    Ok(RepoParams {
        project_id: project.id,
        repo_url,
        token: project.token.trim().to_string(),
        base_pref: project.default_branch.trim().to_string(),
    })
}

fn internal(message: String) -> DiffError {
    DiffError { status: StatusCode::INTERNAL_SERVER_ERROR, message }
}

/// Sous-arbre `path` de `tree` (None s'il n'existe pas ou n'est pas un dossier).
fn subtree<'r>(repo: &'r Repository, tree: &Tree<'r>, path: &str) -> Option<Tree<'r>> {
    let entry = tree.get_path(FsPath::new(path)).ok()?;
    if entry.kind() != Some(ObjectType::Tree) {
        return None;
    }
    repo.find_tree(entry.id()).ok()
}

/// Texte (UTF-8) du fichier `path` de `tree`, s'il existe et n'est pas trop gros.
fn read_text(repo: &Repository, tree: &Tree, path: &str) -> Option<String> {
    let entry = tree.get_path(FsPath::new(path)).ok()?;
    let blob = repo.find_blob(entry.id()).ok()?;
    if blob.size() > MAX_DOC_BYTES || blob.is_binary() {
        return None;
    }
    String::from_utf8(blob.content().to_vec()).ok()
}

/// Titre d'une spec : premier titre de niveau 1 de spec.md, sans le
/// préfixe « Feature Specification: » des modèles Spec Kit.
pub fn spec_title(spec_md: &str) -> Option<String> {
    let line = spec_md.lines().map(str::trim).find(|l| l.starts_with("# "))?;
    let title = line[2..].trim();
    let title = match title.split_once(':') {
        Some((prefix, rest)) if prefix.trim().eq_ignore_ascii_case("feature specification") => rest.trim(),
        _ => title,
    };
    (!title.is_empty()).then(|| title.to_string())
}

/// Fichiers et sous-dossiers d'un dossier (`nom/` pour un dossier), les
/// documents principaux d'abord.
fn dir_entries(tree: &Tree) -> Vec<String> {
    let mut names: Vec<String> = tree
        .iter()
        .filter_map(|e| {
            let name = e.name().ok()?.to_string();
            Some(if e.kind() == Some(ObjectType::Tree) { format!("{name}/") } else { name })
        })
        .collect();
    names.sort_by_key(|n| (MAIN_DOCS.iter().position(|d| d == n).unwrap_or(MAIN_DOCS.len()), n.clone()));
    names
}

/// Ce que la page de liste lit dans le dépôt.
struct SpecScan {
    base: String,
    /// (dossier, titre, documents).
    specs: Vec<(String, String, Vec<String>)>,
    constitution: Option<(String, String)>,
}

/// Constitution du projet : `<spec_dir>/constitution.md`, sinon celle de
/// Spec Kit (`.specify/memory/constitution.md`).
fn constitution(repo: &Repository, tree: &Tree, spec_dir: &str) -> Option<(String, String)> {
    [format!("{spec_dir}/constitution.md"), ".specify/memory/constitution.md".to_string()]
        .into_iter()
        .find_map(|p| read_text(repo, tree, &p).map(|t| (p, t)))
}

fn scan_specs(params: &RepoParams, spec_dir: &str) -> Result<SpecScan, DiffError> {
    let repo = git_diff::fetch_project_repo(params.project_id, &params.repo_url, &params.token)?;
    let (base, commit) = git_diff::base_commit(&repo, &params.base_pref).ok_or_else(|| DiffError {
        status: StatusCode::NOT_FOUND,
        message: "Base branch not found (main / master, or the project's base branch).".into(),
    })?;
    let tree = commit.tree().map_err(|e| internal(format!("Could not read the base tree: {e}")))?;
    let mut specs = vec![];
    if let Some(dir) = subtree(&repo, &tree, spec_dir) {
        for entry in dir.iter() {
            let Ok(name) = entry.name() else { continue };
            if entry.kind() != Some(ObjectType::Tree) || name.starts_with('.') {
                continue;
            }
            let path = format!("{spec_dir}/{name}");
            let Some(sub) = repo.find_tree(entry.id()).ok() else { continue };
            let title = read_text(&repo, &sub, "spec.md")
                .and_then(|t| spec_title(&t))
                .unwrap_or_else(|| name.to_string());
            specs.push((path, title, dir_entries(&sub)));
            if specs.len() >= MAX_SPECS {
                break;
            }
        }
    }
    let constitution = constitution(&repo, &tree, spec_dir);
    Ok(SpecScan { base, specs, constitution })
}

/// Ce que la page d'une spec lit dans le dépôt.
struct SpecRead {
    source: String,
    merged: bool,
    docs: Vec<(String, Option<String>)>,
}

/// Lit le dossier `path` sur la branche de base, sinon sur la première des
/// branches `fallback` (tâches pas encore mergées) qui le contient.
fn read_spec(params: &RepoParams, path: &str, fallback: &[String]) -> Result<SpecRead, DiffError> {
    let repo = git_diff::fetch_project_repo(params.project_id, &params.repo_url, &params.token)?;
    let mut candidates = vec![];
    if let Some((base, commit)) = git_diff::base_commit(&repo, &params.base_pref) {
        candidates.push((base, true, commit));
    }
    for b in fallback.iter().filter(|b| is_safe_branch(b)) {
        if let Some(commit) = git_diff::branch_commit(&repo, b) {
            candidates.push((b.clone(), false, commit));
        }
    }
    for (source, merged, commit) in candidates {
        let tree = commit.tree().map_err(|e| internal(format!("Could not read the tree of {source}: {e}")))?;
        let Some(dir) = subtree(&repo, &tree, path) else { continue };
        let docs = dir_entries(&dir)
            .into_iter()
            .map(|name| {
                let text = name.ends_with(".md").then(|| read_text(&repo, &dir, &name)).flatten();
                (name, text)
            })
            .collect();
        return Ok(SpecRead { source, merged, docs });
    }
    Err(DiffError {
        status: StatusCode::NOT_FOUND,
        message: format!("No folder `{path}` on the base branch nor on the branches of its tasks (not pushed yet?)."),
    })
}

/// Lecture du dépôt hors des threads du runtime async (fetch réseau).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, DiffError> + Send + 'static) -> Result<T, DiffError> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(internal(format!("git task failed: {e}"))))
}

/// Projet `id` avec le token git de l'utilisateur, 404 s'il n'existe pas.
fn load_project(conn: &Connection, user_id: i64, id: i64) -> AppResult<ProjectRow> {
    fetch_projects(conn, user_id)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or(AppError::not_found("Project not found."))
}

/// Tâches du projet rattachées à une spec : nombre par (spec, état).
fn task_counts(conn: &Connection, project_id: i64) -> rusqlite::Result<HashMap<String, Vec<(String, i64)>>> {
    let mut out: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT spec_ref, status, COUNT(*) FROM tasks WHERE project_id = ?1 AND spec_ref != ''
         GROUP BY spec_ref, status",
    )?;
    let rows = stmt.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?)))?;
    for row in rows {
        let (spec, status, n) = row?;
        out.entry(spec).or_default().push((status, n));
    }
    let column = |s: &str| tikedenn_common::STATUSES.iter().position(|c| *c == s).unwrap_or(usize::MAX);
    for counts in out.values_mut() {
        counts.sort_by_key(|(s, _)| column(s));
    }
    Ok(out)
}

/// Tâches rattachées à la spec `path` du projet, et les branches des tâches
/// pas encore terminées (où lire une spec pas encore mergée), la plus
/// récente d'abord.
fn spec_tasks(conn: &Connection, project_id: i64, path: &str) -> rusqlite::Result<(Vec<SpecTask>, Vec<String>)> {
    let mut stmt = conn.prepare(
        "SELECT id, title, status, kind, description, acceptance, branch FROM tasks
         WHERE project_id = ?1 AND spec_ref = ?2 ORDER BY id",
    )?;
    let mut tasks = vec![];
    let mut branches = vec![];
    let rows = stmt.query_map(rusqlite::params![project_id, path], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;
    for row in rows {
        let (id, title, status, kind, description, acceptance, branch) = row?;
        if status != "done" && !branch.is_empty() {
            branches.push(branch);
        }
        let requirements = requirement_ids(&format!("{title}\n{description}\n{acceptance}"));
        tasks.push(SpecTask { id, title, status, kind, requirements });
    }
    branches.reverse();
    Ok((tasks, branches))
}

/// Couverture des exigences citées par spec.md : pour chacune, les tâches
/// implement qui la citent.
pub fn coverage(spec_md: &str, tasks: &[SpecTask]) -> Vec<Requirement> {
    requirement_ids(spec_md)
        .into_iter()
        .map(|id| Requirement {
            tasks: tasks
                .iter()
                .filter(|t| t.kind == "implement" && t.requirements.contains(&id))
                .map(|t| (t.id, t.status.clone()))
                .collect(),
            id,
        })
        .collect()
}

/// Liste des specs d'un projet (branche de base), avec les specs seulement
/// référencées par des tâches (pas encore mergées).
pub async fn specs_page(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> AppResult {
    let (project, counts) = {
        let conn = state.conn()?;
        let project = load_project(&conn, user.id, id)?;
        let counts = task_counts(&conn, id)?;
        (project, counts)
    };
    let spec_dir = spec_dir_or_default(&project.spec_dir).to_string();
    let scan = match repo_params(&project) {
        Ok(params) => {
            let dir = spec_dir.clone();
            blocking(move || scan_specs(&params, &dir)).await
        }
        Err(e) => Err(e),
    };
    let (base, mut specs, constitution, error, status) = match scan {
        Ok(s) => {
            let specs: Vec<SpecItem> = s
                .specs
                .into_iter()
                .map(|(path, title, files)| SpecItem { counts: counts.get(&path).cloned().unwrap_or_default(), path, title, files, on_base: true })
                .collect();
            let constitution = s.constitution.map(|(p, text)| (p, crate::markdown::render(&text)));
            (s.base, specs, constitution, None, StatusCode::OK)
        }
        Err(e) => (String::new(), vec![], None, Some(e.message), e.status),
    };
    // Specs référencées par des tâches mais absentes de la base (en cours
    // d'écriture sur une branche, ou dossier hors de `spec_dir`).
    let mut pending: Vec<SpecItem> = counts
        .iter()
        .filter(|(path, _)| !specs.iter().any(|s| &s.path == *path))
        .map(|(path, c)| SpecItem {
            title: path.rsplit('/').next().unwrap_or(path).to_string(),
            path: path.clone(),
            files: vec![],
            on_base: false,
            counts: c.clone(),
        })
        .collect();
    pending.sort_by(|a, b| a.path.cmp(&b.path));
    specs.extend(pending);
    let mut resp = render(&SpecsTemplate { user: Some(user), project, spec_dir, base, specs, constitution, error });
    *resp.status_mut() = status;
    Ok(resp)
}

#[derive(Deserialize)]
pub struct SpecQuery {
    #[serde(default)]
    path: String,
}

/// Une spec : documents rendus, couverture des exigences, tâches
/// rattachées, création des tâches suivantes (plan, découpage…).
pub async fn spec_page(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Query(q): Query<SpecQuery>,
) -> AppResult<Response> {
    let path = q.path.trim().trim_matches('/').to_string();
    if path.is_empty() || !is_valid_repo_path(&path) {
        return Err(AppError::Http(StatusCode::BAD_REQUEST, "Invalid spec path."));
    }
    let (project, (tasks, branches)) = {
        let conn = state.conn()?;
        (load_project(&conn, user.id, id)?, spec_tasks(&conn, id, &path)?)
    };
    let read = match repo_params(&project) {
        Ok(params) => {
            let p = path.clone();
            blocking(move || read_spec(&params, &p, &branches)).await
        }
        Err(e) => Err(e),
    };
    let (source, merged, docs, error, status) = match read {
        Ok(r) => (r.source, r.merged, r.docs, None, StatusCode::OK),
        Err(e) => (String::new(), false, vec![], Some(e.message), e.status),
    };
    let spec_md = docs.iter().find(|(n, _)| n == "spec.md").and_then(|(_, t)| t.clone()).unwrap_or_default();
    let title = spec_title(&spec_md).unwrap_or_else(|| path.rsplit('/').next().unwrap_or(&path).to_string());
    let requirements = coverage(&spec_md, &tasks);
    let docs = docs
        .into_iter()
        .map(|(name, text)| {
            let note = match (&text, name.ends_with('/'), name.ends_with(".md")) {
                (_, true, _) => "folder".to_string(),
                (None, _, true) => "too large or not UTF-8".to_string(),
                _ => String::new(),
            };
            SpecDoc { html: text.map(|t| crate::markdown::render(&t)), name, note }
        })
        .collect();
    let mut resp = render(&SpecViewTemplate {
        user: Some(user),
        project,
        path,
        title,
        source,
        merged,
        docs,
        requirements,
        tasks,
        error,
    });
    *resp.status_mut() = status;
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_follow_spec_kit_templates() {
        assert_eq!(spec_title("# Feature Specification: Export CSV\n\n**Feature Branch**").as_deref(), Some("Export CSV"));
        assert_eq!(spec_title("intro\n#  Login page  \n# Other").as_deref(), Some("Login page"));
        assert_eq!(spec_title("## Only level 2\n#No space"), None);
        assert_eq!(spec_title("# Note: keep this"), Some("Note: keep this".into()));
    }

    fn task(id: i64, kind: &str, text: &str) -> SpecTask {
        SpecTask { id, title: String::new(), status: "todo".into(), kind: kind.into(), requirements: requirement_ids(text) }
    }

    #[test]
    fn coverage_counts_implement_tasks_citing_each_requirement() {
        let spec = "- **FR-001**: export\n- **FR-002**: filters\n- **SC-001**: under 2 s\n### User Story 1 [US1]";
        let tasks = [task(1, "implement", "Covers FR-001, US1"), task(2, "plan", "FR-002"), task(3, "implement", "fr-001 and SC-001")];
        let cov = coverage(spec, &tasks);
        let summary: Vec<(String, Vec<i64>)> = cov.iter().map(|r| (r.id.clone(), r.tasks.iter().map(|t| t.0).collect())).collect();
        assert_eq!(
            summary,
            vec![
                ("FR-001".to_string(), vec![1, 3]),
                ("FR-002".to_string(), vec![]),
                ("SC-001".to_string(), vec![3]),
                ("US1".to_string(), vec![1]),
            ]
        );
    }

    /// Dépôt de test : specs sur la base, une spec seulement sur une branche.
    fn repo_with_specs(dir: &FsPath) -> Repository {
        let repo = Repository::init_bare(dir).unwrap();
        let sig = git2::Signature::now("t", "t@x").unwrap();
        let blob = |s: &str| repo.blob(s.as_bytes()).unwrap();
        let tree_of = |entries: &[(&str, git2::Oid, i32)]| {
            let mut b = repo.treebuilder(None).unwrap();
            for (n, oid, mode) in entries {
                b.insert(n, *oid, *mode).unwrap();
            }
            b.write().unwrap()
        };
        let one = tree_of(&[
            ("spec.md", blob("# Feature Specification: Export CSV\n- FR-001"), 0o100644),
            ("plan.md", blob("# Plan"), 0o100644),
            ("contracts", tree_of(&[("api.yaml", blob("x"), 0o100644)]), 0o040000),
        ]);
        let specs = tree_of(&[("001-export", one, 0o040000), ("constitution.md", blob("# Principles"), 0o100644)]);
        let root = tree_of(&[("specs", specs, 0o040000)]);
        let base = repo.commit(None, &sig, &sig, "base", &repo.find_tree(root).unwrap(), &[]).unwrap();
        repo.reference("refs/remotes/origin/main", base, true, "").unwrap();
        let two = tree_of(&[("spec.md", blob("# Draft spec"), 0o100644)]);
        let specs2 = tree_of(&[("001-export", one, 0o040000), ("002-draft", two, 0o040000)]);
        let root2 = tree_of(&[("specs", specs2, 0o040000)]);
        let parent = repo.find_commit(base).unwrap();
        let head = repo.commit(None, &sig, &sig, "draft", &repo.find_tree(root2).unwrap(), &[&parent]).unwrap();
        repo.reference("refs/remotes/origin/task/2-draft", head, true, "").unwrap();
        drop(parent);
        repo
    }

    #[test]
    fn spec_folders_are_read_from_the_base_tree() {
        let dir = std::env::temp_dir().join(format!("tkd-specs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = repo_with_specs(&dir);
        let (base, commit) = git_diff::base_commit(&repo, "").unwrap();
        assert_eq!(base, "main");
        let tree = commit.tree().unwrap();
        let specs = subtree(&repo, &tree, "specs").unwrap();
        let one = subtree(&repo, &specs, "001-export").unwrap();
        assert_eq!(dir_entries(&one), ["spec.md", "plan.md", "contracts/"]);
        assert_eq!(spec_title(&read_text(&repo, &one, "spec.md").unwrap()).as_deref(), Some("Export CSV"));
        assert!(subtree(&repo, &tree, "specs/constitution.md").is_none());
        assert_eq!(constitution(&repo, &tree, "specs").unwrap().0, "specs/constitution.md");
        // Spec pas encore mergée : seulement sur la branche de sa tâche.
        assert!(subtree(&repo, &tree, "specs/002-draft").is_none());
        let draft = git_diff::branch_commit(&repo, "task/2-draft").unwrap().tree().unwrap();
        assert!(subtree(&repo, &draft, "specs/002-draft").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
