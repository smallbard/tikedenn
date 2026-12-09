//! Tâches du tableau : modèle (`TaskRow`, états), requêtes (listes triées
//! par colonne, tâche seule avec fichiers et journal), validation des
//! champs, dépendances et écritures (création, modification). Les handlers
//! HTTP sont dans `board`, les changements d'état dans `workflow`.

use crate::order;
use crate::projects::ProjectRow;
use crate::web::{AppError, AppResult};
use crate::workflow::{self, Actor, CLAIM_ACTIVE_SQL, STATE_SEQ_SQL};
use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;
use tikedenn_common::api::{LogEntry, TaskDetail, TaskSummary};
use tikedenn_common::{is_base_branch, is_valid_repo_path, is_valid_task_kind, priority_label, NO_AGENT, PRIORITIES, TASK_KINDS};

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
    /// Nature de la tâche (implement, specify, plan, breakdown).
    pub kind: String,
    /// Dossier de la spec dans le dépôt du projet ('' = aucune).
    pub spec_ref: String,
    /// Question d'un agent en attente d'une réponse humaine.
    pub awaiting_answer: bool,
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

    /// La tâche a-t-elle le type `k` (liste déroulante) ?
    pub fn is_kind(&self, k: &&str) -> bool {
        self.kind == *k
    }

    /// Libellé du type pour les cartes ('' pour implement : pas de badge).
    pub fn kind_badge(&self) -> &'static str {
        kind_badge(&self.kind)
    }

    /// Dernière question posée par un agent (en attente de réponse).
    pub fn pending_question(&self) -> Option<&LogEntry> {
        if !self.awaiting_answer {
            return None;
        }
        self.log.iter().rev().find(|l| l.kind == "question")
    }

    /// Lien vers la page de la spec rattachée (projet requis).
    pub fn spec_url(&self) -> Option<String> {
        let p = self.project.as_ref()?;
        (!self.spec_ref.is_empty())
            .then(|| format!("/projects/{}/specs/view?path={}", p.id, crate::util::urlencode(&self.spec_ref)))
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
            kind: self.kind.clone(),
            spec_ref: self.spec_ref.clone(),
            awaiting_answer: self.awaiting_answer,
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

/// Types de tâche proposés dans les formulaires (valeur, libellé).
pub const KIND_CHOICES: [(&str, &str); 4] = [
    ("implement", "Implement (code)"),
    ("specify", "Specify (write spec.md)"),
    ("plan", "Plan (write plan.md)"),
    ("breakdown", "Break down (create tasks)"),
];

/// Badge d'un type de tâche sur les cartes ('' pour implement).
pub fn kind_badge(kind: &str) -> &'static str {
    match kind {
        "specify" => "📝 spec",
        "plan" => "🧭 plan",
        "breakdown" => "🧩 breakdown",
        _ => "",
    }
}

fn join_ids(ids: &[i64], sep: &str) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(sep)
}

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
        "SELECT t.id AS id, t.status AS status, t.priority AS priority, t.branch AS branch,
                t.approved_sha AS approved_sha, t.title AS title, {description} AS description,
                t.acceptance AS acceptance, t.kind AS kind, t.spec_ref AS spec_ref,
                t.awaiting_answer AS awaiting_answer, t.claimed_by AS claimed_by, t.claimed_until AS claimed_until,
                {CLAIM_ACTIVE_SQL} AS claim_active,
                (SELECT group_concat(depends_on) FROM task_deps WHERE task_id = t.id) AS depends_on,
                (SELECT group_concat(d.depends_on) FROM task_deps d JOIN tasks o ON o.id = d.depends_on
                 WHERE d.task_id = t.id AND o.status != 'done') AS blocked_by,
                u.username AS created_by, t.created_at AS created_at, t.updated_at AS updated_at, {STATE_SEQ_SQL} AS state_seq,
                p.id AS project_id, p.name AS project_name, p.git_repo AS project_git_repo,
                p.default_branch AS project_default_branch, p.publish_name AS project_publish_name,
                p.agent AS project_agent, p.spec_dir AS project_spec_dir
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
    let project = match r.get::<_, Option<i64>>("project_id")? {
        Some(id) => Some(ProjectRow {
            id,
            name: r.get("project_name")?,
            git_repo: r.get("project_git_repo")?,
            default_branch: r.get("project_default_branch")?,
            publish_name: r.get("project_publish_name")?,
            token: String::new(),
            agent: r.get("project_agent")?,
            spec_dir: r.get("project_spec_dir")?,
        }),
        None => None,
    };
    let description: String = r.get("description")?;
    let priority = r.get("priority")?;
    Ok(TaskRow {
        id: r.get("id")?,
        project,
        status: r.get("status")?,
        priority,
        branch: r.get("branch")?,
        approved_sha: r.get("approved_sha")?,
        title: r.get("title")?,
        description_preview: first_line_preview(&description),
        description: if full { description } else { String::new() },
        acceptance: r.get("acceptance")?,
        kind: r.get("kind")?,
        spec_ref: r.get("spec_ref")?,
        awaiting_answer: r.get("awaiting_answer")?,
        claimed_by: r.get("claimed_by")?,
        claimed_until: r.get("claimed_until")?,
        claim_active: r.get("claim_active")?,
        depends_on: parse_id_list(r.get("depends_on")?),
        blocked_by: parse_id_list(r.get("blocked_by")?),
        created_by: r.get("created_by")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        files: vec![],
        log: vec![],
        state_seq: r.get("state_seq")?,
        eff_priority: priority,
        inherited_from: None,
        rank: 0,
        is_next: false,
        first_waiting: false,
    })
}

/// Première ligne non vide de la description, tronquée à 140 caractères.
pub fn first_line_preview(description: &str) -> String {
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
pub fn count_done(conn: &Connection, project_id: Option<i64>) -> rusqlite::Result<usize> {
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
                id: r.get("id")?,
                name: r.get("name")?,
                size: r.get("size")?,
                mime: r.get("mime")?,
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
pub fn parse_deps(s: &str) -> Vec<i64> {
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

/// Champs d'une tâche validés, prêts à être enregistrés.
pub struct ValidTask {
    pub title: String,
    pub description: String,
    pub acceptance: String,
    pub project_id: Option<i64>,
    pub priority: i64,
    pub branch: String,
    pub depends_on: Vec<i64>,
    pub kind: String,
    pub spec_ref: String,
}

/// Type et spec d'une tâche, validés et normalisés (`kind` vide =
/// implement ; slashs de début et de fin retirés du chemin de la spec).
pub fn validate_spec_fields(kind: &str, spec_ref: &str) -> Result<(String, String), String> {
    let kind = match kind.trim() {
        "" => tikedenn_common::DEFAULT_KIND,
        k => k,
    };
    if !is_valid_task_kind(kind) {
        return Err(format!("Unknown task kind '{kind}' (expected one of: {}).", TASK_KINDS.join(", ")));
    }
    let spec_ref = spec_ref.trim().trim_matches('/');
    if !is_valid_repo_path(spec_ref) {
        return Err(
            "Invalid spec path: a folder of the repository such as specs/001-export-csv (letters, digits, '-', '_', '.')."
                .into(),
        );
    }
    if kind != "implement" && kind != "specify" && spec_ref.is_empty() {
        return Err(format!("A {kind} task needs the spec it works on (e.g. specs/001-export-csv)."));
    }
    Ok((kind.to_string(), spec_ref.to_string()))
}

/// Champs normalisés par [`validate_task`] : titre, projet, branche.
pub type CheckedFields = (String, Option<i64>, String);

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
) -> rusqlite::Result<Result<CheckedFields, String>> {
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

/// Insère une tâche dans l'état initial `status` (`draft`, ou `todo` pour un
/// humain depuis l'UI) et journalise sa création, en une transaction.
pub fn insert_task(conn: &Connection, actor: &Actor, t: &ValidTask, status: &str) -> rusqlite::Result<i64> {
    crate::db::atomic(conn, |conn| insert_task_tx(conn, actor, t, status))
}

fn insert_task_tx(conn: &Connection, actor: &Actor, t: &ValidTask, status: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO tasks (user_id, project_id, status, priority, branch, title, description, acceptance, kind, spec_ref)
         VALUES (?1, ?2, ?8, ?3, ?4, ?5, ?6, ?7, ?9, ?10)",
        rusqlite::params![
            actor.user().id,
            t.project_id,
            t.priority,
            t.branch,
            t.title,
            t.description,
            t.acceptance,
            status,
            t.kind,
            t.spec_ref
        ],
    )?;
    let id = conn.last_insert_rowid();
    save_deps(conn, id, &t.depends_on)?;
    workflow::log(conn, id, actor, "move", &format!("Created in {status}"))?;
    Ok(id)
}

/// Valeurs actuelles en base des champs éditables d'une tâche.
pub fn current_fields(conn: &Connection, id: i64) -> rusqlite::Result<Option<ValidTask>> {
    let Some(mut t) = conn
        .query_row(
            "SELECT title, description, acceptance, project_id, priority, branch, kind, spec_ref FROM tasks WHERE id = ?1",
            [id],
            |r| {
                Ok(ValidTask {
                    title: r.get("title")?,
                    description: r.get("description")?,
                    acceptance: r.get("acceptance")?,
                    project_id: r.get("project_id")?,
                    priority: r.get("priority")?,
                    branch: r.get("branch")?,
                    depends_on: vec![],
                    kind: r.get("kind")?,
                    spec_ref: r.get("spec_ref")?,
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
pub fn norm_text(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_string()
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
        ("kind", new.kind != old.kind),
        ("spec", new.spec_ref != old.spec_ref),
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
                priority = ?5, branch = ?6, kind = ?8, spec_ref = ?9, updated_at = datetime('now'),
                approved_sha = CASE WHEN branch = ?6 THEN approved_sha ELSE '' END
         WHERE id = ?7",
        rusqlite::params![
            new.title,
            new.description,
            new.acceptance,
            new.project_id,
            new.priority,
            new.branch,
            id,
            new.kind,
            new.spec_ref
        ],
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
    fn spec_fields_are_validated() {
        assert_eq!(validate_spec_fields("", ""), Ok(("implement".into(), String::new())));
        assert_eq!(validate_spec_fields(" plan ", "/specs/001-a/"), Ok(("plan".into(), "specs/001-a".into())));
        assert_eq!(validate_spec_fields("specify", ""), Ok(("specify".into(), String::new())));
        assert!(validate_spec_fields("breakdown", "").unwrap_err().contains("needs the spec"));
        assert!(validate_spec_fields("deploy", "").is_err());
        assert!(validate_spec_fields("implement", "../etc").is_err());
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
