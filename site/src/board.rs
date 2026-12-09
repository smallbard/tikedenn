//! Tableau kanban (handlers HTTP) : la page et son fragment rafraîchi,
//! création, édition (fusion avec les changements faits entre-temps),
//! déplacement et suppression des tâches, suspension des agents. Le modèle
//! et les requêtes sont dans `tasks`, les fichiers joints dans `files`, les
//! changements d'état dans `workflow::move_task`.

use crate::auth::CurrentUser;
use crate::projects::{fetch_projects, ProjectRow};
use crate::tasks::{
    apply_task_changes, count_done, current_fields, fetch_one_task, fetch_tasks, insert_task, norm_text, parse_deps,
    validate_spec_fields, validate_task, Status, TaskFilter, TaskRow, ValidTask, KIND_CHOICES, STATUSES,
};
use crate::web::{redirect_with_error, render, AppError, AppResult};
use crate::workflow::{self, Actor, WfError, WfResult};
use crate::AppState;
use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use sha2::Digest;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use tikedenn_common::{is_valid_status, DEFAULT_PRIORITY, PRIORITIES};

/// Une colonne du tableau et ses tâches.
pub struct Column {
    pub status: &'static Status,
    pub tasks: Vec<TaskRow>,
    /// Tâches de l'état non affichées (colonne done limitée, `DONE_LIMIT`).
    pub hidden: usize,
}

impl Column {
    /// Nombre total de tâches dans l'état, affichées ou non.
    pub fn total(&self) -> usize {
        self.tasks.len() + self.hidden
    }

    /// Colonne done plus longue que ce qu'en montre le tableau par défaut.
    pub fn over_done_limit(&self) -> bool {
        self.status.value == "done" && self.total() as i64 > DONE_LIMIT
    }
}

/// Tâches affichées par défaut dans la colonne done (les plus récemment
/// terminées) ; `?done=all` les affiche toutes.
pub const DONE_LIMIT: i64 = 30;

#[derive(Template)]
#[template(path = "dashboard.html")]
pub struct DashboardTemplate {
    pub projects: Vec<ProjectRow>,
    /// Le tableau, inclus par le gabarit (`board_frag.html`) : ses champs
    /// sont accessibles directement via `Deref`.
    pub board: BoardTemplate,
}

impl std::ops::Deref for DashboardTemplate {
    type Target = BoardTemplate;
    fn deref(&self) -> &BoardTemplate {
        &self.board
    }
}

/// Le tableau seul (rafraîchissement périodique htmx).
#[derive(Template)]
#[template(path = "board_frag.html")]
pub struct BoardTemplate {
    /// Pour le jeton CSRF des formulaires du fragment.
    pub user: Option<CurrentUser>,
    /// Id du projet de filtre sélectionné (0 = tous).
    pub selected_project: i64,
    pub columns: Vec<Column>,
    /// Agents suspendus depuis le tableau (bandeau et bouton).
    pub suspension: Option<workflow::Suspension>,
    /// Colonne done complète (`?done=all`), préservée au rafraîchissement.
    pub all_done: bool,
    /// Empreinte du tableau rendu (`stamp`), renvoyée par htmx dans
    /// `X-Board-Version` : inchangé → 204, rien n'est remplacé.
    pub version: String,
}

impl BoardTemplate {
    /// Calcule l'empreinte du tableau (rendu sans empreinte, haché) et la
    /// pose dans `version`.
    fn stamp(&mut self) -> AppResult<()> {
        self.version.clear();
        let html = self.render().map_err(|e| AppError::Internal(format!("template error: {e}")))?;
        let digest = sha2::Sha256::digest(html.as_bytes());
        self.version = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
        Ok(())
    }
}

#[derive(Template)]
#[template(path = "task_edit.html")]
pub struct TaskEditTemplate {
    pub user: Option<CurrentUser>,
    pub task: TaskRow,
    pub projects: Vec<ProjectRow>,
    pub statuses: &'static [Status],
    pub priorities: &'static [&'static str],
    pub kinds: &'static [(&'static str, &'static str)],
    /// Filtre projet actif du tableau, à préserver au retour.
    pub filter: i64,
    pub error: Option<String>,
    /// Commit relu par l'approbation (page du diff seulement ; vide ici :
    /// l'approbation porte alors sur la tête de la branche à cet instant).
    pub head_sha: String,
}

#[derive(Template)]
#[template(path = "task_new.html")]
pub struct TaskNewTemplate {
    pub user: Option<CurrentUser>,
    pub projects: Vec<ProjectRow>,
    pub priorities: &'static [&'static str],
    pub kinds: &'static [(&'static str, &'static str)],
    /// Projet présélectionné (et filtre à préserver au retour).
    pub selected_project: i64,
    /// Type et spec présélectionnés (boutons de la page d'une spec).
    pub kind: String,
    pub spec_ref: String,
    pub error: Option<String>,
}

impl TaskNewTemplate {
    /// Type présélectionné (liste déroulante) ; implement par défaut.
    pub fn is_kind(&self, k: &&str) -> bool {
        match self.kind.as_str() {
            "" => *k == tikedenn_common::DEFAULT_KIND,
            kind => kind == *k,
        }
    }
}

#[derive(Deserialize)]
pub struct BoardQuery {
    /// Filtre par projet : tolère « project= » (vide, via « All projects ») → None.
    #[serde(default, deserialize_with = "deserialize_opt_i64")]
    project: Option<i64>,
    /// « all » : toute la colonne done (sinon les `DONE_LIMIT` dernières).
    done: Option<String>,
    /// Message d'erreur à réafficher (pages de création / d'édition).
    error: Option<String>,
    /// Page de création : type et spec présélectionnés.
    kind: Option<String>,
    spec: Option<String>,
}

/// Option<i64> tolérante : champ absent OU chaîne vide → None.
/// (serde traite par défaut « project= » comme Some("") qui échoue le parse.)
fn deserialize_opt_i64<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    if s.is_empty() {
        Ok(None)
    } else {
        s.parse::<i64>().map(Some).map_err(serde::de::Error::custom)
    }
}

impl BoardQuery {
    fn all_done(&self) -> bool {
        self.done.as_deref() == Some("all")
    }
}

/// Colonnes du tableau (filtre projet appliqué s'il existe) ; la colonne
/// done est limitée aux `DONE_LIMIT` dernières tâches sauf avec `all_done`.
fn board_columns(conn: &Connection, projects: &[ProjectRow], selected: i64, all_done: bool) -> rusqlite::Result<Vec<Column>> {
    let project_id = projects.iter().any(|p| p.id == selected).then_some(selected);
    let filter = TaskFilter { project_id, status: None, done_limit: (!all_done).then_some(DONE_LIMIT) };
    let mut tasks = fetch_tasks(conn, &filter)?;
    let mut columns = Vec::with_capacity(STATUSES.len());
    for status in &STATUSES {
        let (col, rest): (Vec<_>, Vec<_>) = tasks.drain(..).partition(|t| t.status == status.value);
        tasks = rest;
        let hidden = match filter.done_limit {
            Some(_) if status.value == "done" => count_done(conn, project_id)?.saturating_sub(col.len()),
            _ => 0,
        };
        columns.push(Column { status, tasks: col, hidden });
    }
    Ok(columns)
}

/// Projets visibles et tableau (filtre projet, colonne done limitée ou
/// complète) : partagé par la page et son fragment rafraîchi.
fn load_board(state: &AppState, user: CurrentUser, q: &BoardQuery) -> AppResult<(Vec<ProjectRow>, BoardTemplate)> {
    let selected = q.project.unwrap_or(0);
    let conn = state.conn()?;
    let projects = fetch_projects(&conn, user.id)?;
    let board = BoardTemplate {
        columns: board_columns(&conn, &projects, selected, q.all_done())?,
        suspension: workflow::suspension(&conn)?,
        user: Some(user),
        selected_project: selected,
        all_done: q.all_done(),
        version: String::new(),
    };
    Ok((projects, board))
}

/// Tableau de bord : le kanban, filtrable par projet.
pub async fn dashboard(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<BoardQuery>,
) -> AppResult {
    let (projects, mut board) = load_board(&state, user, &q)?;
    board.stamp()?;
    Ok(render(&DashboardTemplate { projects, board }))
}

/// Fragment du tableau, rechargé périodiquement par htmx (suivi en direct
/// du travail des agents).
pub async fn board_fragment(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<BoardQuery>,
    headers: HeaderMap,
) -> AppResult {
    let (_, mut board) = load_board(&state, user, &q)?;
    board.stamp()?;
    let shown = headers.get("x-board-version").and_then(|v| v.to_str().ok());
    if shown == Some(board.version.as_str()) {
        // htmx ne remplace rien sur un 204 : survol, défilement des
        // colonnes et focus sont préservés.
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    Ok(render(&board))
}

/// Page de création d'une tâche (formulaire sur sa propre page).
pub async fn new_task_page(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<BoardQuery>,
) -> AppResult {
    let projects = fetch_projects(&*state.conn()?, user.id)?;
    Ok(render(&TaskNewTemplate {
        user: Some(user),
        projects,
        priorities: &PRIORITIES,
        kinds: &KIND_CHOICES,
        selected_project: q.project.unwrap_or(0),
        kind: q.kind.unwrap_or_default(),
        spec_ref: q.spec.unwrap_or_default(),
        error: q.error,
    }))
}

/// Page d'édition d'une tâche : le formulaire complet, la revue (si la
/// tâche attend une revue), le journal, les fichiers joints.
pub async fn edit_task_page(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Query(q): Query<BoardQuery>,
) -> AppResult {
    let conn = state.conn()?;
    let task = fetch_one_task(&conn, id)?;
    let projects = fetch_projects(&conn, user.id)?;
    Ok(render(&TaskEditTemplate {
        user: Some(user),
        task,
        projects,
        statuses: &STATUSES,
        priorities: &PRIORITIES,
        kinds: &KIND_CHOICES,
        filter: q.project.unwrap_or(0),
        error: q.error,
        head_sha: String::new(),
    }))
}

/// Redirection vers la page d'édition d'une tâche (avec message d'erreur optionnel).
pub fn redirect_edit(id: i64, filter: i64, error: Option<&str>) -> Response {
    redirect_with_error(&format!("/tasks/{id}/edit?project={filter}"), error)
}

fn redirect_dashboard(filter: i64) -> Response {
    Redirect::to(&format!("/dashboard?project={filter}")).into_response()
}

/// Refus du workflow → retour sur la page d'édition avec le message ; une
/// erreur BDD reste une erreur 500.
pub fn wf_redirect(id: i64, filter: i64, e: WfError) -> AppResult {
    match e {
        WfError::Db(e) => Err(e.into()),
        e => Ok(redirect_edit(id, filter, Some(&e.message()))),
    }
}

#[derive(Deserialize)]
pub struct TaskForm {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    acceptance: String,
    /// Id du projet (0 = aucun).
    #[serde(default)]
    project: i64,
    #[serde(default = "default_priority")]
    priority: i64,
    /// Branche git optionnelle associée à la tâche.
    #[serde(default)]
    branch: String,
    /// Ids des tâches dont celle-ci dépend (« 12, 15 »).
    #[serde(default)]
    depends_on: String,
    /// Type de la tâche (vide = implement).
    #[serde(default)]
    kind: String,
    /// Dossier de la spec dans le dépôt du projet.
    #[serde(default)]
    spec_ref: String,
    /// État cible (bouton d'état de la page d'édition) ; vide = inchangé.
    #[serde(default)]
    status: String,
    /// Filtre projet actif du tableau, à préserver au retour (0 = tous).
    #[serde(default)]
    filter: i64,
    /// Valeurs des champs à l'ouverture de la page d'édition (champs cachés) :
    /// un champ que l'humain n'a pas touché garde sa valeur actuelle en base,
    /// même si un agent l'a changée entre-temps (voir `merge_field`). Absents
    /// (création, ancien formulaire) : les champs soumis remplacent tout.
    orig_title: Option<String>,
    orig_description: Option<String>,
    orig_acceptance: Option<String>,
    orig_project: Option<i64>,
    orig_priority: Option<i64>,
    orig_branch: Option<String>,
    orig_depends_on: Option<String>,
    orig_kind: Option<String>,
    orig_spec_ref: Option<String>,
}

fn default_priority() -> i64 {
    DEFAULT_PRIORITY
}

fn validate_form(conn: &Connection, task_id: i64, f: &TaskForm) -> rusqlite::Result<Result<ValidTask, String>> {
    if !f.status.is_empty() && !is_valid_status(&f.status) {
        return Ok(Err("Unknown task state.".into()));
    }
    let deps = parse_deps(&f.depends_on);
    let (kind, spec_ref) = match validate_spec_fields(&f.kind, &f.spec_ref) {
        Ok(v) => v,
        Err(msg) => return Ok(Err(msg)),
    };
    let checked = validate_task(conn, task_id, &f.title, Some(f.project), f.priority, &f.branch, &deps)?;
    Ok(checked.map(|(title, project_id, branch)| ValidTask {
        title,
        description: f.description.trim().to_string(),
        acceptance: f.acceptance.trim().to_string(),
        project_id,
        priority: f.priority,
        branch,
        depends_on: deps,
        kind,
        spec_ref,
    }))
}

/// Création d'une tâche : en draft, ou directement en todo (bouton
/// « Create in To do », `status=todo`). Redirige vers le tableau.
pub async fn create_task(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Form(f): Form<TaskForm>,
) -> AppResult {
    let conn = state.conn()?;
    let status = if f.status == "todo" { "todo" } else { "draft" };
    let created = crate::db::atomic(&conn, |conn| -> rusqlite::Result<Result<i64, String>> {
        match validate_form(conn, 0, &f)? {
            Ok(t) => insert_task(conn, &Actor::Human(user), &t, status).map(Ok),
            Err(msg) => Ok(Err(msg)),
        }
    })?;
    if let Err(msg) = created {
        let url = format!(
            "/tasks/new?project={}&kind={}&spec={}",
            f.filter,
            crate::util::urlencode(&f.kind),
            crate::util::urlencode(&f.spec_ref)
        );
        return Ok(redirect_with_error(&url, Some(&msg)));
    }
    Ok(redirect_dashboard(f.filter))
}

/// Met à jour une tâche (champs et, via les boutons d'état, son état).
/// Redirige vers la page d'édition.
pub async fn update_task(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<TaskForm>,
) -> AppResult {
    let conn = state.conn()?;
    let saved = save_task_edit(&conn, &Actor::Human(user.clone()), id, &f)?;
    if let Err(msg) = saved {
        return Ok(redirect_edit(id, f.filter, Some(&msg)));
    }
    drop(conn);
    if !f.status.is_empty() {
        if let Err(e) = move_as_human(&state, &user, id, &f.status).await? {
            return wf_redirect(id, f.filter, e);
        }
    }
    Ok(redirect_edit(id, f.filter, None))
}

/// Fusion à trois voies d'un champ du formulaire d'édition : `orig` est la
/// valeur affichée à l'ouverture de la page, `current` celle en base.
/// Champ non touché → valeur en base ; touché → valeur soumise, sauf si la
/// base a aussi changé vers une autre valeur (`Err` : conflit).
fn merge_field<T: Clone, K: PartialEq>(submitted: T, orig: Option<T>, current: &T, key: impl Fn(&T) -> K) -> Result<T, ()> {
    let Some(orig) = orig else { return Ok(submitted) };
    let (s, o, c) = (key(&submitted), key(&orig), key(current));
    if s == o {
        Ok(current.clone())
    } else if c == o || c == s {
        Ok(submitted)
    } else {
        Err(())
    }
}

/// Enregistre le formulaire d'édition : seuls les champs modifiés par
/// l'humain sont écrits (un agent a pu poser la branche entre-temps), un
/// champ modifié des deux côtés est refusé comme conflit. Validation,
/// écritures et journal (« Updated … », comme l'API) en une transaction.
/// `Ok(Err(msg))` : message à afficher sur la page d'édition.
pub fn save_task_edit(conn: &Connection, actor: &Actor, id: i64, f: &TaskForm) -> Result<Result<(), String>, AppError> {
    crate::db::atomic(conn, |conn| {
        if !f.status.is_empty() && !is_valid_status(&f.status) {
            return Ok(Err("Unknown task state.".into()));
        }
        let Some(cur) = current_fields(conn, id)? else {
            return Err(AppError::not_found("Task not found."));
        };
        let mut conflicts = vec![];
        let mut merge_text = |name: &'static str, submitted: &str, orig: &Option<String>, current: &String| {
            merge_field(submitted.to_string(), orig.clone(), current, |s| norm_text(s)).unwrap_or_else(|()| {
                conflicts.push(name);
                current.clone()
            })
        };
        let title = merge_text("title", &f.title, &f.orig_title, &cur.title);
        let description = merge_text("description", &f.description, &f.orig_description, &cur.description);
        let acceptance = merge_text("acceptance criteria", &f.acceptance, &f.orig_acceptance, &cur.acceptance);
        let branch = merge_text("branch", &f.branch, &f.orig_branch, &cur.branch);
        let kind = merge_text("kind", &f.kind, &f.orig_kind, &cur.kind);
        let spec_ref = merge_text("spec", &f.spec_ref, &f.orig_spec_ref, &cur.spec_ref);
        let cur_project = cur.project_id.unwrap_or(0);
        let project = merge_field(f.project, f.orig_project, &cur_project, |p| *p).unwrap_or_else(|()| {
            conflicts.push("project");
            cur_project
        });
        let priority = merge_field(f.priority, f.orig_priority, &cur.priority, |p| *p).unwrap_or_else(|()| {
            conflicts.push("priority");
            cur.priority
        });
        let deps = merge_field(parse_deps(&f.depends_on), f.orig_depends_on.as_deref().map(parse_deps), &cur.depends_on, |d| {
            d.clone()
        })
        .unwrap_or_else(|()| {
            conflicts.push("dependencies");
            cur.depends_on.clone()
        });
        if !conflicts.is_empty() {
            return Ok(Err(format!(
                "Not saved: the {} of this task changed since you opened this page. Check the current values below and apply your changes again.",
                conflicts.join(", ")
            )));
        }
        let (kind, spec_ref) = match validate_spec_fields(&kind, &spec_ref) {
            Ok(v) => v,
            Err(msg) => return Ok(Err(msg)),
        };
        let (title, project_id, branch) =
            match validate_task(conn, id, &title, Some(project), priority, &branch, &deps)? {
                Ok(v) => v,
                Err(msg) => return Ok(Err(msg)),
            };
        let new = ValidTask {
            title,
            description: description.trim().to_string(),
            acceptance: acceptance.trim().to_string(),
            project_id,
            priority,
            branch,
            depends_on: deps,
            kind,
            spec_ref,
        };
        apply_task_changes(conn, actor, id, &cur, &new)?;
        Ok(Ok(()))
    })
}

/// Changement d'état demandé par un humain : passer en « To deploy »
/// approuve la tâche au commit actuel de sa branche (voir
/// `review::approve_task`).
async fn move_as_human(state: &AppState, user: &CurrentUser, id: i64, to: &str) -> Result<WfResult, AppError> {
    let conn = state.conn()?;
    let from: Option<String> =
        conn.query_row("SELECT status FROM tasks WHERE id = ?1", [id], |r| r.get(0)).optional()?;
    if let Some(from) = from.filter(|s| to == "deploy" && s != "deploy") {
        drop(conn);
        return crate::review::approve_task(state, user, id, "", "", &from).await;
    }
    Ok(workflow::move_task(&conn, &Actor::Human(user.clone()), id, to, None))
}

#[derive(Deserialize)]
pub struct MoveForm {
    status: String,
}

/// Déplace une tâche vers un autre état (glisser-déposer du tableau, appelé
/// en fetch) : 204, ou le message d'erreur avec le statut http adéquat.
pub async fn move_task(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<MoveForm>,
) -> AppResult {
    match move_as_human(&state, &user, id, &f.status).await? {
        Ok(()) => Ok(axum::http::StatusCode::NO_CONTENT.into_response()),
        Err(WfError::Db(e)) => Err(e.into()),
        Err(e) => Ok((e.status(), e.message()).into_response()),
    }
}

#[derive(Deserialize)]
pub struct FilterForm {
    /// Filtre projet actif (préserve la vue après l'action).
    #[serde(default)]
    filter: i64,
}

/// Suspend les agents : ils finissent leurs tâches en cours mais n'en
/// prennent plus en todo (voir `workflow::suspension`).
pub async fn suspend_agents(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Form(f): Form<FilterForm>,
) -> AppResult {
    workflow::suspend_agents(&*state.conn()?, &user.username)?;
    Ok(redirect_dashboard(f.filter))
}

/// Lève la suspension des agents.
pub async fn resume_agents(State(state): State<AppState>, Form(f): Form<FilterForm>) -> AppResult {
    workflow::resume_agents(&*state.conn()?)?;
    Ok(redirect_dashboard(f.filter))
}

/// Supprime une tâche (fichiers, journal et dépendances en cascade).
/// Redirige vers le tableau (le filtre projet est préservé).
pub async fn delete_task(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(f): Form<FilterForm>,
) -> AppResult {
    state.conn()?.execute("DELETE FROM tasks WHERE id = ?1", [id])?;
    Ok(redirect_dashboard(f.filter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{find_task, fetch_task_with_token, first_line_preview};

    fn edit_setup() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        crate::db::init_app_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO users (username, email, pass_hash) VALUES ('olivier', 'o@x', 'h');
             INSERT INTO tasks (user_id, title, description, status) VALUES (1, 'a', 'old spec', 'progress'), (1, 'b', '', 'todo');",
        )
        .unwrap();
        conn
    }

    fn human() -> Actor {
        Actor::Human(CurrentUser { id: 1, username: "olivier".into(), is_admin: false, to_review: 0, to_answer: 0, csrf: String::new() })
    }

    /// Le formulaire tel que la page d'édition l'affiche pour la tâche 1
    /// (branche vide à l'ouverture).
    fn opened_form() -> TaskForm {
        TaskForm {
            title: "a".into(),
            description: "old spec".into(),
            acceptance: String::new(),
            project: 0,
            priority: default_priority(),
            branch: String::new(),
            depends_on: String::new(),
            kind: "implement".into(),
            spec_ref: String::new(),
            status: String::new(),
            filter: 0,
            orig_title: Some("a".into()),
            orig_description: Some("old spec".into()),
            orig_acceptance: Some(String::new()),
            orig_project: Some(0),
            orig_priority: Some(default_priority()),
            orig_branch: Some(String::new()),
            orig_depends_on: Some(String::new()),
            orig_kind: Some("implement".into()),
            orig_spec_ref: Some(String::new()),
        }
    }

    fn save(conn: &Connection, f: &TaskForm) -> Result<(), String> {
        save_task_edit(conn, &human(), 1, f).ok().expect("database error")
    }

    fn task_log(conn: &Connection) -> Vec<String> {
        let mut stmt = conn.prepare("SELECT body FROM task_log WHERE task_id = 1 ORDER BY id").unwrap();
        stmt.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }

    #[test]
    fn edit_keeps_fields_changed_meanwhile_and_logs_changes() {
        let conn = edit_setup();
        conn.execute("UPDATE tasks SET priority = 1 WHERE id = 1", []).unwrap();
        let mut f = opened_form();
        f.orig_priority = Some(1);
        f.priority = 1;
        // Entre-temps, l'agent pose la branche.
        conn.execute("UPDATE tasks SET branch = 'task/1-a' WHERE id = 1", []).unwrap();
        // L'humain retouche la description (fins de ligne du navigateur).
        f.description = "new\r\nspec".into();
        assert_eq!(save(&conn, &f), Ok(()));
        let cur = current_fields(&conn, 1).unwrap().unwrap();
        assert_eq!(cur.branch, "task/1-a");
        assert_eq!(norm_text(&cur.description), "new\nspec");
        assert_eq!(task_log(&conn), vec!["Updated description"]);
        // Renvoyer le même formulaire ne change rien et ne journalise rien.
        let mut again = opened_form();
        again.orig_priority = Some(1);
        again.priority = 1;
        again.orig_branch = Some("task/1-a".into());
        again.branch = "task/1-a".into();
        again.orig_description = Some("new\nspec".into());
        again.description = "new\r\nspec".into();
        assert_eq!(save(&conn, &again), Ok(()));
        assert_eq!(task_log(&conn).len(), 1);
        // Changements de l'humain sur branche, priorité, dépendances : journalisés.
        again.branch = "task/1-b".into();
        again.priority = 3;
        again.depends_on = "2".into();
        assert_eq!(save(&conn, &again), Ok(()));
        let cur = current_fields(&conn, 1).unwrap().unwrap();
        assert_eq!((cur.branch.as_str(), cur.priority, cur.depends_on), ("task/1-b", 3, vec![2]));
        assert_eq!(task_log(&conn)[1..], ["Branch set to `task/1-b`", "Updated priority, dependencies"]);
    }

    #[test]
    fn edit_of_a_field_changed_meanwhile_is_a_conflict() {
        let conn = edit_setup();
        conn.execute("UPDATE tasks SET branch = 'task/1-a', description = 'agent spec' WHERE id = 1", []).unwrap();
        let mut f = opened_form();
        f.branch = "task/1-human".into();
        f.title = "renamed".into();
        let msg = save(&conn, &f).unwrap_err();
        assert!(msg.contains("branch"), "{msg}");
        let cur = current_fields(&conn, 1).unwrap().unwrap();
        assert_eq!((cur.title.as_str(), cur.branch.as_str()), ("a", "task/1-a"));
        assert!(task_log(&conn).is_empty());
        // Même valeur des deux côtés : pas de conflit.
        f.branch = "task/1-a".into();
        assert_eq!(save(&conn, &f), Ok(()));
        assert_eq!(current_fields(&conn, 1).unwrap().unwrap().description, "agent spec");
        assert_eq!(task_log(&conn), vec!["Updated title"]);
    }

    #[test]
    fn edit_without_original_values_overwrites() {
        let conn = edit_setup();
        conn.execute("UPDATE tasks SET branch = 'task/1-a' WHERE id = 1", []).unwrap();
        let f = TaskForm {
            orig_title: None,
            orig_description: None,
            orig_acceptance: None,
            orig_project: None,
            orig_priority: None,
            orig_branch: None,
            orig_depends_on: None,
            orig_kind: None,
            orig_spec_ref: None,
            ..opened_form()
        };
        assert_eq!(save(&conn, &f), Ok(()));
        assert_eq!(current_fields(&conn, 1).unwrap().unwrap().branch, "");
        assert_eq!(task_log(&conn), vec!["Branch cleared"]);
    }

    #[test]
    fn board_limits_done_column_and_loads_only_the_preview() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_app_schema(&conn).unwrap();
        let long = format!("\n  \n  {}\nsecond line", "é".repeat(150));
        conn.execute_batch(
            "INSERT INTO users (username, email, pass_hash) VALUES ('u', 'u@x', 'h');
             INSERT INTO projects (name) VALUES ('P'), ('Q');
             INSERT INTO project_tokens (project_id, user_id, token) VALUES (1, 1, 'secret');
             INSERT INTO tasks (user_id, project_id, title, status) VALUES (1, 1, 'todo', 'todo');",
        )
        .unwrap();
        conn.execute("UPDATE tasks SET description = ?1 WHERE id = 1", [&long]).unwrap();
        // 35 tâches done dans P et 2 dans Q, terminées dans l'ordre inverse de
        // leur id pour P (la plus récemment terminée n'est pas la plus récente).
        for i in 0..37 {
            let project = if i < 35 { 1 } else { 2 };
            conn.execute("INSERT INTO tasks (user_id, project_id, title, status) VALUES (1, ?1, 't', 'done')", [project])
                .unwrap();
        }
        for id in (2..=38).rev() {
            conn.execute("INSERT INTO task_log (task_id, author, kind) VALUES (?1, 'u', 'move')", [id]).unwrap();
        }
        let p = fetch_projects(&conn, 1).unwrap();
        let cols = board_columns(&conn, &p, 0, false).unwrap();
        let done = cols.iter().find(|c| c.status.value == "done").unwrap();
        assert_eq!((done.tasks.len(), done.hidden, done.total()), (30, 7, 37));
        // Les 30 terminées en dernier : ids 2 à 31, la plus récente en haut.
        assert_eq!(done.tasks.first().unwrap().id, 2);
        assert_eq!(done.tasks.last().unwrap().id, 31);
        assert!(done.over_done_limit());
        let html = BoardTemplate { user: None, selected_project: 0, columns: cols, suspension: None, all_done: false, version: String::new() }.render().unwrap();
        assert!(html.contains(r#"data-total="37""#) && html.contains("Show all 37 done tasks"), "{html}");
        let cols = board_columns(&conn, &p, 0, true).unwrap();
        let html = BoardTemplate { user: None, selected_project: 0, columns: cols, suspension: None, all_done: true, version: String::new() }.render().unwrap();
        assert!(html.contains("project=0&amp;done=all\"") && html.contains("Show only the last 30"), "{html}");
        let cols = board_columns(&conn, &p, 2, false).unwrap();
        let done = cols.iter().find(|c| c.status.value == "done").unwrap();
        assert_eq!((done.tasks.len(), done.hidden), (2, 0));
        let cols = board_columns(&conn, &p, 1, true).unwrap();
        let done = cols.iter().find(|c| c.status.value == "done").unwrap();
        assert_eq!((done.tasks.len(), done.hidden), (35, 0));
        // Cartes : aperçu seulement, ni description ni token.
        let todo = &cols.iter().find(|c| c.status.value == "todo").unwrap().tasks[0];
        assert_eq!(todo.description_preview, first_line_preview(&long));
        assert!(todo.description.is_empty());
        assert!(todo.project.as_ref().unwrap().token.is_empty());
        // L'API sans limite liste tout.
        assert_eq!(fetch_tasks(&conn, &TaskFilter::default()).unwrap().len(), 38);
        // Une tâche seule : description complète ; token seulement sur demande.
        let one = find_task(&conn, 1).unwrap().unwrap();
        assert_eq!(one.description, long);
        assert!(one.project.as_ref().unwrap().token.is_empty());
        let with = fetch_task_with_token(&conn, 1, 1).ok().unwrap();
        assert_eq!(with.project.unwrap().token, "secret");
        assert_eq!(fetch_task_with_token(&conn, 2, 1).ok().unwrap().project.unwrap().token, "");
    }
}
