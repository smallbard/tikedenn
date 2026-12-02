//! Tableau kanban, partagé par tous les utilisateurs : tâches dans les états
//! draft / todo / progress / review / deploy / done, filtrables par projet,
//! avec description longue, critères d'acceptation, priorité, dépendances,
//! branche git optionnelle, fichiers joints (voir `files`) et journal (voir
//! `workflow`). Les changements d'état passent par `workflow::move_task`.

use crate::auth::CurrentUser;
use crate::projects::{fetch_projects, ProjectRow};
use crate::web::{redirect_with_error, render, AppError, AppResult};
use crate::order;
use crate::workflow::{self, Actor, WfError, WfResult, CLAIM_ACTIVE_SQL, STATE_SEQ_SQL};
use crate::AppState;
use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use std::collections::HashMap;
use tikedenn_common::api::{LogEntry, TaskDetail, TaskSummary};
use tikedenn_common::{is_base_branch, is_valid_status, priority_label, DEFAULT_PRIORITY, NO_AGENT, PRIORITIES};

/// Un état du tableau (valeur en BDD + libellé affiché).
pub struct Status {
    pub value: &'static str,
    pub label: &'static str,
}

/// États du tableau, dans l'ordre du gauche vers la droite.
pub const STATUSES: [Status; 6] = [
    Status { value: "draft", label: "Draft" },
    Status { value: "todo", label: "To do" },
    Status { value: "progress", label: "In progress" },
    Status { value: "review", label: "To review" },
    Status { value: "deploy", label: "To deploy" },
    Status { value: "done", label: "Done" },
];

pub struct FileRow {
    pub id: i64,
    pub name: String,
    pub size: i64,
    pub mime: String,
}

impl FileRow {
    pub fn size_kb(&self) -> i64 {
        self.size / 1024
    }
}

pub struct TaskRow {
    pub id: i64,
    pub project: Option<ProjectRow>,
    pub status: String,
    /// 0 = basse … 3 = urgente.
    pub priority: i64,
    /// Branche git optionnelle associée à la tâche (diff vs la branche de base).
    pub branch: String,
    /// Commit de la branche approuvé (état deploy, voir `workflow::approve`).
    pub approved_sha: String,
    pub title: String,
    pub description: String,
    /// Critères d'acceptation (ce que la revue vérifiera).
    pub acceptance: String,
    /// Première ligne de la description, pour l'affichage compact de la carte.
    pub description_preview: String,
    /// Détenteur de la prise en charge (« utilisateur/agent »), même expirée.
    pub claimed_by: String,
    pub claimed_until: Option<String>,
    pub claim_active: bool,
    /// Toutes les dépendances, et celles qui ne sont pas encore terminées.
    pub depends_on: Vec<i64>,
    pub blocked_by: Vec<i64>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Fichiers joints et journal (chargés seulement pour une tâche seule).
    pub files: Vec<FileRow>,
    pub log: Vec<LogEntry>,
    /// Ordre d'arrivée dans l'état actuel (id du dernier changement d'état).
    pub state_seq: i64,
    /// Priorité effective (héritée des tâches qui attendent celle-ci) et la
    /// tâche dont elle vient (voir `order.rs`).
    pub eff_priority: i64,
    pub inherited_from: Option<i64>,
    /// Colonne todo : rang dans l'ordre de traitement (1 = première), tâche
    /// qu'un agent prendra ensuite, première tâche en attente de dépendances.
    pub rank: usize,
    pub is_next: bool,
    pub first_waiting: bool,
}

impl TaskRow {
    /// Id du projet associé (0 si aucun) — pour la comparaison dans les templates.
    pub fn project_id_or_zero(&self) -> i64 {
        self.project.as_ref().map_or(0, |p| p.id)
    }

    /// La tâche a-t-elle la priorité d'index `i` (liste déroulante) ?
    pub fn is_priority(&self, i: &usize) -> bool {
        *i as i64 == self.priority
    }

    pub fn priority_label(&self) -> &'static str {
        priority_label(self.priority)
    }

    pub fn eff_priority_label(&self) -> &'static str {
        priority_label(self.eff_priority)
    }

    /// Dépendances au format du champ d'édition (« 12, 15 »).
    pub fn depends_on_text(&self) -> String {
        join_ids(&self.depends_on, ", ")
    }

    pub fn blocked_text(&self) -> String {
        join_ids(&self.blocked_by, " #")
    }

    /// Description et critères d'acceptation rendus en Markdown (HTML nettoyé).
    pub fn description_html(&self) -> String {
        crate::markdown::render(&self.description)
    }

    pub fn acceptance_html(&self) -> String {
        crate::markdown::render(&self.acceptance)
    }

    /// Dernier rapport d'agent (résumé soumis à la revue).
    pub fn last_report(&self) -> Option<&LogEntry> {
        self.log.iter().rev().find(|l| l.kind == "report")
    }

    pub fn to_summary(&self) -> TaskSummary {
        TaskSummary {
            id: self.id,
            title: self.title.clone(),
            status: self.status.clone(),
            priority: self.priority,
            project_id: self.project.as_ref().map(|p| p.id),
            project: self.project.as_ref().map(|p| p.name.clone()),
            branch: self.branch.clone(),
            claimed_by: (!self.claimed_by.is_empty()).then(|| self.claimed_by.clone()),
            claimed_until: self.claimed_until.clone(),
            claim_active: self.claim_active,
            blocked_by: self.blocked_by.clone(),
            updated_at: self.updated_at.clone(),
        }
    }

    pub fn to_detail(&self) -> TaskDetail {
        TaskDetail {
            summary: self.to_summary(),
            description: self.description.clone(),
            acceptance: self.acceptance.clone(),
            created_by: self.created_by.clone(),
            created_at: self.created_at.clone(),
            depends_on: self.depends_on.clone(),
            repo: self.project.as_ref().map(ProjectRow::to_api),
            approved_sha: self.approved_sha.clone(),
            files: self
                .files
                .iter()
                .map(|f| tikedenn_common::api::FileInfo {
                    id: f.id,
                    name: f.name.clone(),
                    size: f.size,
                    mime: f.mime.clone(),
                })
                .collect(),
            log: self.log.clone(),
        }
    }
}

fn join_ids(ids: &[i64], sep: &str) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(sep)
}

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

/// Colonnes communes à `fetch_tasks` et `find_task` (lues par `task_from_row`).
/// Le token git n'est pas chargé (voir `fetch_task_with_token`). Avec
/// `full = false` (cartes, listes), la description n'est lue que jusqu'au
/// texte de l'aperçu : ses 141 premiers caractères après les blancs initiaux
/// (`first_line_preview` en garde au plus 140, le 141e signale la coupure).
fn task_select(full: bool) -> String {
    let description = if full {
        "t.description"
    } else {
        "substr(ltrim(t.description, char(9, 10, 13, 32)), 1, 141)"
    };
    format!(
        "SELECT t.id, p.id, p.name, p.git_repo, p.default_branch, p.publish_name, p.agent,
                t.status, t.priority, t.branch, t.title, {description}, t.acceptance,
                t.claimed_by, t.claimed_until, {CLAIM_ACTIVE_SQL},
                (SELECT group_concat(depends_on) FROM task_deps WHERE task_id = t.id),
                (SELECT group_concat(d.depends_on) FROM task_deps d JOIN tasks o ON o.id = d.depends_on
                 WHERE d.task_id = t.id AND o.status != 'done'),
                u.username, t.created_at, t.updated_at, {STATE_SEQ_SQL}, t.approved_sha
         FROM tasks t LEFT JOIN projects p ON p.id = t.project_id
         LEFT JOIN users u ON u.id = t.user_id"
    )
}

/// Liste d'ids séparés par des virgules (group_concat), triée.
fn parse_id_list(s: Option<String>) -> Vec<i64> {
    let mut ids: Vec<i64> = s
        .unwrap_or_default()
        .split(',')
        .filter_map(|x| x.trim().parse().ok())
        .collect();
    ids.sort_unstable();
    ids
}

/// Construit une `TaskRow` (sans fichiers ni journal) depuis une ligne de
/// `task_select(full)` ; sans `full`, seul l'aperçu de la description est rempli.
fn task_from_row(r: &rusqlite::Row, full: bool) -> rusqlite::Result<TaskRow> {
    let project = match r.get::<_, Option<i64>>(1)? {
        Some(id) => Some(ProjectRow {
            id,
            name: r.get(2)?,
            git_repo: r.get(3)?,
            default_branch: r.get(4)?,
            publish_name: r.get(5)?,
            token: String::new(),
            agent: r.get(6)?,
        }),
        None => None,
    };
    let description: String = r.get(11)?;
    Ok(TaskRow {
        id: r.get(0)?,
        project,
        status: r.get(7)?,
        priority: r.get(8)?,
        branch: r.get(9)?,
        approved_sha: r.get(22)?,
        title: r.get(10)?,
        description_preview: first_line_preview(&description),
        description: if full { description } else { String::new() },
        acceptance: r.get(12)?,
        claimed_by: r.get(13)?,
        claimed_until: r.get(14)?,
        claim_active: r.get(15)?,
        depends_on: parse_id_list(r.get(16)?),
        blocked_by: parse_id_list(r.get(17)?),
        created_by: r.get(18)?,
        created_at: r.get(19)?,
        updated_at: r.get(20)?,
        files: vec![],
        log: vec![],
        state_seq: r.get(21)?,
        eff_priority: r.get(8)?,
        inherited_from: None,
        rank: 0,
        is_next: false,
        first_waiting: false,
    })
}

/// Première ligne non vide de la description, tronquée à 140 caractères.
fn first_line_preview(description: &str) -> String {
    let Some(line) = description.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return String::new();
    };
    match line.char_indices().nth(140) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// Filtre des listes de tâches (tableau, API).
#[derive(Default)]
pub struct TaskFilter<'a> {
    pub project_id: Option<i64>,
    pub status: Option<&'a str>,
    /// Ne garder que les N tâches done les plus récemment terminées.
    pub done_limit: Option<i64>,
}

/// Tâches du tableau (sans leurs fichiers, description réduite à l'aperçu),
/// par état puis dans l'ordre de leur colonne (`order_tasks`).
pub fn fetch_tasks(conn: &Connection, f: &TaskFilter) -> rusqlite::Result<Vec<TaskRow>> {
    let sql = format!(
        "{} WHERE (?1 IS NULL OR t.project_id = ?1) AND (?2 IS NULL OR t.status = ?2)
           AND (?3 IS NULL OR t.status != 'done' OR t.id IN (
                SELECT t.id FROM tasks t
                WHERE t.status = 'done' AND (?1 IS NULL OR t.project_id = ?1)
                ORDER BY {STATE_SEQ_SQL} DESC, t.id DESC LIMIT ?3))",
        task_select(false)
    );
    let mut tasks = conn
        .prepare(&sql)?
        .query_map(rusqlite::params![f.project_id, f.status, f.done_limit], |r| task_from_row(r, false))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    order_tasks(conn, &mut tasks)?;
    Ok(tasks)
}

/// Nombre de tâches done (filtre projet éventuel).
fn count_done(conn: &Connection, project_id: Option<i64>) -> rusqlite::Result<usize> {
    conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE status = 'done' AND (?1 IS NULL OR project_id = ?1)",
        [project_id],
        |r| r.get(0),
    )
}

/// Trie les tâches par état, puis dans chaque colonne :
/// - draft : les prêtes, puis celles qui attendent une dépendance
///   (séparateur) ; dans chaque groupe, priorité effective puis la plus
///   récemment créée en haut (souvent passée aussitôt en todo ; les vieux
///   brouillons restent en bas) ;
/// - todo : ordre de traitement (`order::Graph::plan`), annoté du début des
///   tâches en attente, du rang et de la prochaine tâche des agents ;
/// - progress, review : arrivée dans l'état (la plus ancienne en haut) ;
/// - deploy : priorité puis approbation, comme le worker ;
/// - done : la plus récemment terminée en haut.
fn order_tasks(conn: &Connection, tasks: &mut [TaskRow]) -> rusqlite::Result<()> {
    let graph = order::Graph::load(conn)?;
    let eff = graph.effective();
    let plan_of = |status| -> HashMap<i64, usize> { graph.plan(status, &eff).into_iter().enumerate().map(|(i, id)| (id, i)).collect() };
    let plan = plan_of("todo");
    for t in tasks.iter_mut() {
        if let Some(e) = eff.get(&t.id) {
            t.eff_priority = e.priority;
            t.inherited_from = e.inherited_from;
        }
    }
    let column = |s: &str| STATUSES.iter().position(|c| c.value == s).unwrap_or(STATUSES.len());
    tasks.sort_by_key(|t| {
        let key = match t.status.as_str() {
            "draft" => (i64::from(!graph.is_ready(t.id)), -t.eff_priority, -t.id),
            "todo" => (plan.get(&t.id).map_or(i64::MAX, |&i| i as i64), 0, 0),
            "deploy" => (-t.priority, t.state_seq, t.id),
            "done" => (-t.state_seq, -t.id, 0),
            _ => (t.state_seq, t.id, 0),
        };
        (column(&t.status), key)
    });
    // Séparateur « en attente » en draft et en todo ; rang et « next » en todo.
    let mut draft_waiting_found = false;
    for t in tasks.iter_mut().filter(|t| t.status == "draft") {
        if !graph.is_ready(t.id) && !draft_waiting_found {
            t.first_waiting = true;
            draft_waiting_found = true;
        }
    }
    let (mut rank, mut next_found, mut waiting_found) = (0, false, false);
    for t in tasks.iter_mut().filter(|t| t.status == "todo") {
        rank += 1;
        t.rank = rank;
        let ready = graph.is_ready(t.id);
        let for_agents = t.project.as_ref().is_none_or(|p| p.agent != NO_AGENT);
        if ready && for_agents && !next_found {
            t.is_next = true;
            next_found = true;
        }
        if !ready && !waiting_found {
            t.first_waiting = true;
            waiting_found = true;
        }
    }
    Ok(())
}

fn fetch_files(conn: &Connection, task_id: i64) -> rusqlite::Result<Vec<FileRow>> {
    conn.prepare("SELECT id, name, size, mime FROM files WHERE task_id = ?1 ORDER BY id")?
        .query_map([task_id], |r| {
            Ok(FileRow {
                id: r.get(0)?,
                name: r.get(1)?,
                size: r.get(2)?,
                mime: r.get(3)?,
            })
        })?
        .collect()
}

/// Une tâche avec ses fichiers et son journal ; `None` si elle n'existe pas.
/// Sans token git (voir `fetch_task_with_token`).
pub fn find_task(conn: &Connection, id: i64) -> rusqlite::Result<Option<TaskRow>> {
    let sql = format!("{} WHERE t.id = ?1", task_select(true));
    let Some(mut task) = conn.query_row(&sql, [id], |r| task_from_row(r, true)).optional()? else {
        return Ok(None);
    };
    task.files = fetch_files(conn, task.id)?;
    task.log = workflow::fetch_log(conn, task.id)?;
    Ok(Some(task))
}

/// Comme `find_task`, avec un 404 si la tâche n'existe pas.
pub fn fetch_one_task(conn: &Connection, id: i64) -> AppResult<TaskRow> {
    find_task(conn, id)?.ok_or(AppError::not_found("Task not found."))
}

/// Comme `fetch_one_task`, avec le token git de l'utilisateur pour le projet
/// de la tâche (clone d'un dépôt privé : diff, tête de branche).
pub fn fetch_task_with_token(conn: &Connection, user_id: i64, id: i64) -> AppResult<TaskRow> {
    let mut task = fetch_one_task(conn, id)?;
    if let Some(p) = task.project.as_mut() {
        p.token = crate::projects::user_token(conn, p.id, user_id)?;
    }
    Ok(task)
}

/// Projet à enregistrer pour l'id reçu du formulaire : `Some(None)` pour
/// « aucun projet » (id <= 0), `Some(Some(id))` s'il existe, `None` s'il est inconnu.
fn resolve_project(conn: &Connection, id: i64) -> rusqlite::Result<Option<Option<i64>>> {
    if id <= 0 {
        return Ok(Some(None));
    }
    let found = conn
        .query_row("SELECT id FROM projects WHERE id = ?1", [id], |r| r.get(0))
        .optional()?;
    Ok(found.map(Some))
}

/// Nom de branche git raisonnablement sûr (ne sert qu'aux refs git2, mais on
/// évite les noms pathologiques : ref parents, slash ou tiret initial, etc.).
pub fn is_safe_branch(b: &str) -> bool {
    let b = b.trim();
    !b.is_empty()
        && b.len() <= 200
        && !b.starts_with(['-', '.', '/'])
        && !b.ends_with('/')
        && !b.contains("..")
        && b.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '_' | '-'))
}

/// Ids de dépendances saisis librement (« 12, #15 16 »).
fn parse_deps(s: &str) -> Vec<i64> {
    normalize_deps(&s.split(|c: char| !c.is_ascii_digit()).filter_map(|x| x.parse().ok()).collect::<Vec<_>>())
}

/// Dépendances triées et sans doublon (`[1, 1]` deviendrait sinon deux
/// lignes de `task_deps` avec la même clé primaire).
pub fn normalize_deps(deps: &[i64]) -> Vec<i64> {
    let mut ids = deps.to_vec();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Vérifie les dépendances de la tâche `task_id` (0 = tâche à créer) :
/// tâches existantes, pas elle-même, pas de cycle.
fn check_deps(conn: &Connection, task_id: i64, deps: &[i64]) -> rusqlite::Result<Result<(), String>> {
    for &d in deps {
        if d == task_id {
            return Ok(Err("A task cannot depend on itself.".into()));
        }
        let exists = conn
            .query_row("SELECT 1 FROM tasks WHERE id = ?1", [d], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Ok(Err(format!("Dependency #{d} does not exist.")));
        }
        // Cycle : la tâche est-elle atteignable depuis la dépendance ?
        let cycle = task_id != 0
            && conn
                .query_row(
                    "WITH RECURSIVE r(id) AS (SELECT ?1 UNION SELECT d.depends_on FROM task_deps d JOIN r ON d.task_id = r.id)
                     SELECT 1 FROM r WHERE id = ?2",
                    [d, task_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
        if cycle {
            return Ok(Err(format!("Dependency #{d} would create a cycle.")));
        }
    }
    Ok(Ok(()))
}

/// Remplace les dépendances d'une tâche (doublons ignorés), en une
/// transaction.
pub fn save_deps(conn: &Connection, task_id: i64, deps: &[i64]) -> rusqlite::Result<()> {
    crate::db::atomic(conn, |conn| {
        conn.execute("DELETE FROM task_deps WHERE task_id = ?1", [task_id])?;
        for d in normalize_deps(deps) {
            conn.execute("INSERT INTO task_deps (task_id, depends_on) VALUES (?1, ?2)", [task_id, d])?;
        }
        Ok(())
    })
}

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
}

#[derive(Template)]
#[template(path = "task_edit.html")]
pub struct TaskEditTemplate {
    pub user: Option<CurrentUser>,
    pub task: TaskRow,
    pub projects: Vec<ProjectRow>,
    pub statuses: &'static [Status],
    pub priorities: &'static [&'static str],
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
    /// Projet présélectionné (et filtre à préserver au retour).
    pub selected_project: i64,
    pub error: Option<String>,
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
    };
    Ok((projects, board))
}

/// Tableau de bord : le kanban, filtrable par projet.
pub async fn dashboard(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<BoardQuery>,
) -> AppResult {
    let (projects, board) = load_board(&state, user, &q)?;
    Ok(render(&DashboardTemplate { projects, board }))
}

/// Fragment du tableau, rechargé périodiquement par htmx (suivi en direct
/// du travail des agents).
pub async fn board_fragment(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(q): Query<BoardQuery>,
) -> AppResult {
    let (_, board) = load_board(&state, user, &q)?;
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
        selected_project: q.project.unwrap_or(0),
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
}

fn default_priority() -> i64 {
    DEFAULT_PRIORITY
}

/// Champs d'une tâche validés, prêts à être enregistrés.
pub struct ValidTask {
    pub title: String,
    pub description: String,
    pub acceptance: String,
    pub project_id: Option<i64>,
    pub priority: i64,
    pub branch: String,
    pub depends_on: Vec<i64>,
}

/// Valide les champs d'une tâche (`task_id` = 0 pour une création).
/// `Ok(Err(msg))` : erreur de saisie à afficher ; `Err` : erreur BDD.
pub fn validate_task(
    conn: &Connection,
    task_id: i64,
    title: &str,
    project: Option<i64>,
    priority: i64,
    branch: &str,
    depends_on: &[i64],
) -> rusqlite::Result<Result<(String, Option<i64>, String), String>> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 200 {
        return Ok(Err("Task title must be 1 to 200 characters.".into()));
    }
    let branch = branch.trim();
    if !branch.is_empty() && !is_safe_branch(branch) {
        return Ok(Err("Invalid branch name.".into()));
    }
    if !(0..PRIORITIES.len() as i64).contains(&priority) {
        return Ok(Err("Unknown priority.".into()));
    }
    let Some(project_id) = resolve_project(conn, project.unwrap_or(0))? else {
        return Ok(Err("Unknown project.".into()));
    };
    // Une tâche ne travaille jamais sur la branche de base de son projet
    // (main/master si aucune n'est configurée) : le worker la réinitialiserait,
    // y pousserait sans revue ou la supprimerait après le déploiement.
    let base: String = match project_id {
        Some(id) => conn.query_row("SELECT default_branch FROM projects WHERE id = ?1", [id], |r| r.get(0))?,
        None => String::new(),
    };
    if is_base_branch(branch, &base) {
        let base = if base.trim().is_empty() { "main/master".to_string() } else { format!("`{}`", base.trim()) };
        return Ok(Err(format!(
            "The task branch cannot be the base branch of the project ({base}): use a dedicated branch such as task/<id>-<title>."
        )));
    }
    if let Err(msg) = check_deps(conn, task_id, depends_on)? {
        return Ok(Err(msg));
    }
    Ok(Ok((title.to_string(), project_id, branch.to_string())))
}

fn validate_form(conn: &Connection, task_id: i64, f: &TaskForm) -> rusqlite::Result<Result<ValidTask, String>> {
    if !f.status.is_empty() && !is_valid_status(&f.status) {
        return Ok(Err("Unknown task state.".into()));
    }
    let deps = parse_deps(&f.depends_on);
    let checked = validate_task(conn, task_id, &f.title, Some(f.project), f.priority, &f.branch, &deps)?;
    Ok(checked.map(|(title, project_id, branch)| ValidTask {
        title,
        description: f.description.trim().to_string(),
        acceptance: f.acceptance.trim().to_string(),
        project_id,
        priority: f.priority,
        branch,
        depends_on: deps,
    }))
}

/// Insère une tâche dans l'état initial `status` (`draft`, ou `todo` pour un
/// humain depuis l'UI) et journalise sa création, en une transaction.
pub fn insert_task(conn: &Connection, actor: &Actor, t: &ValidTask, status: &str) -> rusqlite::Result<i64> {
    crate::db::atomic(conn, |conn| insert_task_tx(conn, actor, t, status))
}

fn insert_task_tx(conn: &Connection, actor: &Actor, t: &ValidTask, status: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO tasks (user_id, project_id, status, priority, branch, title, description, acceptance)
         VALUES (?1, ?2, ?8, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            actor.user().id,
            t.project_id,
            t.priority,
            t.branch,
            t.title,
            t.description,
            t.acceptance,
            status
        ],
    )?;
    let id = conn.last_insert_rowid();
    save_deps(conn, id, &t.depends_on)?;
    workflow::log(conn, id, actor, "move", &format!("Created in {status}"))?;
    Ok(id)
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
        let url = format!("/tasks/new?project={}", f.filter);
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

/// Valeurs actuelles en base des champs éditables d'une tâche.
fn current_fields(conn: &Connection, id: i64) -> rusqlite::Result<Option<ValidTask>> {
    let Some(mut t) = conn
        .query_row(
            "SELECT title, description, acceptance, project_id, priority, branch FROM tasks WHERE id = ?1",
            [id],
            |r| {
                Ok(ValidTask {
                    title: r.get(0)?,
                    description: r.get(1)?,
                    acceptance: r.get(2)?,
                    project_id: r.get(3)?,
                    priority: r.get(4)?,
                    branch: r.get(5)?,
                    depends_on: vec![],
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut stmt = conn.prepare("SELECT depends_on FROM task_deps WHERE task_id = ?1")?;
    let deps = stmt.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?;
    t.depends_on = normalize_deps(&deps);
    Ok(Some(t))
}

/// Texte comparable : le navigateur renvoie les fins de ligne en CRLF.
fn norm_text(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_string()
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
        };
        apply_task_changes(conn, actor, id, &cur, &new)?;
        Ok(Ok(()))
    })
}

/// Écrit les champs `new` d'une tâche dont les valeurs actuelles sont `old`
/// et journalise ce qui a changé (« Branch set to … », « Updated … »).
/// Changer la branche invalide le commit approuvé. Rien n'est écrit si rien
/// ne change. Renvoie `true` si la tâche a été modifiée.
pub fn apply_task_changes(
    conn: &Connection,
    actor: &Actor,
    id: i64,
    old: &ValidTask,
    new: &ValidTask,
) -> rusqlite::Result<bool> {
    let mut changed = vec![];
    for (name, differs) in [
        ("title", new.title != old.title),
        ("description", norm_text(&new.description) != norm_text(&old.description)),
        ("acceptance criteria", norm_text(&new.acceptance) != norm_text(&old.acceptance)),
        ("project", new.project_id != old.project_id),
        ("priority", new.priority != old.priority),
        ("dependencies", normalize_deps(&new.depends_on) != normalize_deps(&old.depends_on)),
    ] {
        if differs {
            changed.push(name);
        }
    }
    let branch_changed = new.branch != old.branch;
    if changed.is_empty() && !branch_changed {
        return Ok(false);
    }
    conn.execute(
        "UPDATE tasks SET title = ?1, description = ?2, acceptance = ?3, project_id = ?4,
                priority = ?5, branch = ?6, updated_at = datetime('now'),
                approved_sha = CASE WHEN branch = ?6 THEN approved_sha ELSE '' END
         WHERE id = ?7",
        rusqlite::params![new.title, new.description, new.acceptance, new.project_id, new.priority, new.branch, id],
    )?;
    if changed.contains(&"dependencies") {
        save_deps(conn, id, &new.depends_on)?;
    }
    if branch_changed {
        let body = if new.branch.is_empty() { "Branch cleared".to_string() } else { format!("Branch set to `{}`", new.branch) };
        workflow::log(conn, id, actor, "comment", &body)?;
    }
    if !changed.is_empty() {
        workflow::log(conn, id, actor, "comment", &format!("Updated {}", changed.join(", ")))?;
    }
    Ok(true)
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

    #[test]
    fn safe_branch_names() {
        for ok in ["main", "feature/my-change", "fix_1.2", "a/b/c"] {
            assert!(is_safe_branch(ok), "{ok}");
        }
        let too_long = "x".repeat(201);
        for bad in ["", "-x", ".x", "/x", "x/", "a..b", "a b", "a~1", "a:b", too_long.as_str()] {
            assert!(!is_safe_branch(bad), "{bad}");
        }
    }

    #[test]
    fn preview_is_first_non_empty_line_truncated() {
        assert_eq!(first_line_preview(""), "");
        assert_eq!(first_line_preview("\n  \n  hello \nworld"), "hello");
        let long = "é".repeat(150);
        assert_eq!(first_line_preview(&long), format!("{}…", "é".repeat(140)));
    }

    #[test]
    fn dependencies_are_parsed_and_cycles_rejected() {
        assert_eq!(parse_deps("12, #15 12;3"), vec![3, 12, 15]);
        assert!(parse_deps(" ").is_empty());
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_app_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO tasks (title) VALUES ('a'), ('b'), ('c');
             INSERT INTO task_deps VALUES (2, 1), (3, 2);",
        )
        .unwrap();
        assert!(check_deps(&conn, 3, &[1]).unwrap().is_ok());
        assert!(check_deps(&conn, 1, &[3]).unwrap().is_err()); // 1 → 3 → 2 → 1
        assert!(check_deps(&conn, 1, &[1]).unwrap().is_err());
        assert!(check_deps(&conn, 0, &[9]).unwrap().is_err());
    }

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
        Actor::Human(CurrentUser { id: 1, username: "olivier".into(), is_admin: false, to_review: 0, csrf: String::new() })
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
            status: String::new(),
            filter: 0,
            orig_title: Some("a".into()),
            orig_description: Some("old spec".into()),
            orig_acceptance: Some(String::new()),
            orig_project: Some(0),
            orig_priority: Some(default_priority()),
            orig_branch: Some(String::new()),
            orig_depends_on: Some(String::new()),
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
        let html = BoardTemplate { user: None, selected_project: 0, columns: cols, suspension: None, all_done: false }.render().unwrap();
        assert!(html.contains(r#"data-total="37""#) && html.contains("Show all 37 done tasks"), "{html}");
        let cols = board_columns(&conn, &p, 0, true).unwrap();
        let html = BoardTemplate { user: None, selected_project: 0, columns: cols, suspension: None, all_done: true }.render().unwrap();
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

    #[test]
    fn sql_preview_matches_full_preview() {
        let conn = Connection::open_in_memory().unwrap();
        let cases = [
            String::new(),
            "\r\n\t  hello \nworld".into(),
            "x".repeat(140),
            format!("{}  \nnext", "y".repeat(139)),
            "z".repeat(141),
            "é".repeat(200),
        ];
        for d in cases {
            let cut: String = conn
                .query_row("SELECT substr(ltrim(?1, char(9, 10, 13, 32)), 1, 141)", [&d], |r| r.get(0))
                .unwrap();
            assert_eq!(first_line_preview(&cut), first_line_preview(&d), "{d:?}");
        }
    }
}
