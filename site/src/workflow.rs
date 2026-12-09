//! Cycle de vie des tâches, commun à l'UI (humains) et à l'API (agents) :
//! changements d'état (avec les restrictions des agents), prise en charge
//! d'une tâche par un agent (bail renouvelable), journal de la tâche,
//! suspension des agents.

use crate::auth::CurrentUser;
use crate::notify;
use axum::http::StatusCode;
use rusqlite::{Connection, OptionalExtension};
use tikedenn_common::{agent_may_move, api::LogEntry, is_valid_status, NO_AGENT};

/// Durée par défaut d'une prise en charge (renouvelée par le worker).
pub const DEFAULT_CLAIM_MINUTES: i64 = 60;
const MAX_CLAIM_MINUTES: i64 = 24 * 60;

/// Auteur d'une action : un humain (UI, session) ou un agent (API, token).
#[derive(Clone)]
pub enum Actor {
    Human(CurrentUser),
    Agent {
        user: CurrentUser,
        /// Nom du token (identité de l'agent).
        token: String,
    },
}

impl Actor {
    pub fn user(&self) -> &CurrentUser {
        match self {
            Actor::Human(u) | Actor::Agent { user: u, .. } => u,
        }
    }

    /// Nom de l'agent ('' pour un humain).
    pub fn agent_name(&self) -> &str {
        match self {
            Actor::Human(_) => "",
            Actor::Agent { token, .. } => token,
        }
    }

    pub fn is_agent(&self) -> bool {
        matches!(self, Actor::Agent { .. })
    }

    /// Identité de prise en charge : « utilisateur » ou « utilisateur/agent ».
    pub fn claimer(&self) -> String {
        match self {
            Actor::Human(u) => u.username.clone(),
            Actor::Agent { user, token } => format!("{}/{token}", user.username),
        }
    }
}

/// Refus d'une action du workflow (message destiné à l'utilisateur / l'agent).
#[derive(Debug)]
pub enum WfError {
    NotFound,
    Forbidden(String),
    Conflict(String),
    Invalid(String),
    Db(rusqlite::Error),
}

impl WfError {
    pub fn status(&self) -> StatusCode {
        match self {
            WfError::NotFound => StatusCode::NOT_FOUND,
            WfError::Forbidden(_) => StatusCode::FORBIDDEN,
            WfError::Conflict(_) => StatusCode::CONFLICT,
            WfError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            WfError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn message(&self) -> String {
        match self {
            WfError::NotFound => "Task not found.".into(),
            WfError::Forbidden(m) | WfError::Conflict(m) | WfError::Invalid(m) => m.clone(),
            WfError::Db(_) => "Internal error.".into(),
        }
    }
}

impl From<rusqlite::Error> for WfError {
    fn from(e: rusqlite::Error) -> Self {
        WfError::Db(e)
    }
}

pub type WfResult<T = ()> = Result<T, WfError>;

/// État courant d'une tâche, pour décider d'une transition.
struct TaskState {
    status: String,
    title: String,
    claimed_by: String,
    claim_active: bool,
    /// Agent du projet de la tâche ('' sans projet).
    project_agent: String,
    blocked_by: Vec<i64>,
    /// Type de la tâche (implement, specify, plan, breakdown).
    kind: String,
    /// Question d'un agent en attente d'une réponse humaine.
    awaiting_answer: bool,
}

/// Ordre d'arrivée d'une tâche dans son état actuel (alias `t`) : id de son
/// dernier changement d'état dans le journal (0 si aucun).
pub const STATE_SEQ_SQL: &str =
    "COALESCE((SELECT MAX(l.id) FROM task_log l WHERE l.task_id = t.id AND l.kind = 'move'), 0)";

/// Condition SQL « prise en charge active » (bail non expiré) sur l'alias `t`.
pub const CLAIM_ACTIVE_SQL: &str =
    "(t.claimed_by != '' AND t.claimed_until IS NOT NULL AND t.claimed_until >= datetime('now'))";

/// Dépendances non terminées d'une tâche.
pub fn blocked_by(conn: &Connection, task_id: i64) -> rusqlite::Result<Vec<i64>> {
    conn.prepare(
        "SELECT d.depends_on FROM task_deps d JOIN tasks o ON o.id = d.depends_on
         WHERE d.task_id = ?1 AND o.status != 'done' ORDER BY d.depends_on",
    )?
    .query_map([task_id], |r| r.get(0))?
    .collect()
}

/// État courant d'une tâche (statut) — accès unique pour l'UI et l'API ;
/// `NotFound` si elle n'existe pas.
pub fn task_status(conn: &Connection, id: i64) -> WfResult<String> {
    Ok(task_state(conn, id)?.status)
}

/// Vérifie qu'un acteur peut écrire sur une tâche (journal, pièces jointes) :
/// elle existe, et un agent n'écrit pas sur un projet réservé aux humains.
pub fn check_may_write(conn: &Connection, actor: &Actor, id: i64) -> WfResult {
    check_agent_allowed(actor, &task_state(conn, id)?)
}

fn task_state(conn: &Connection, id: i64) -> WfResult<TaskState> {
    let sql = format!(
        "SELECT t.status, t.title, t.claimed_by, {CLAIM_ACTIVE_SQL}, COALESCE(p.agent, ''), t.kind, t.awaiting_answer
         FROM tasks t LEFT JOIN projects p ON p.id = t.project_id WHERE t.id = ?1"
    );
    let (status, title, claimed_by, claim_active, project_agent, kind, awaiting_answer) = conn
        .query_row(&sql, [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
        })
        .optional()?
        .ok_or(WfError::NotFound)?;
    Ok(TaskState {
        status,
        title,
        claimed_by,
        claim_active,
        project_agent,
        blocked_by: blocked_by(conn, id)?,
        kind,
        awaiting_answer,
    })
}

/// Les tâches d'un projet réservé aux humains (agent « none ») ne peuvent
/// être ni prises ni déplacées par un agent.
fn check_agent_allowed(actor: &Actor, st: &TaskState) -> WfResult {
    if actor.is_agent() && st.project_agent == NO_AGENT {
        return Err(WfError::Forbidden("This task belongs to a project reserved for humans (agent: none).".into()));
    }
    Ok(())
}

/// Un agent ne modifie une tâche (champs, branche, projet) qu'en todo,
/// progress ou review : un brouillon attend la décision d'un humain, une
/// tâche approuvée ou terminée ne doit plus bouger. Il ne peut pas non plus
/// la faire entrer dans un projet réservé aux humains ni l'en sortir.
/// `new_project` : projet de la tâche après modification. Sans effet pour
/// un humain.
pub fn check_agent_may_edit(conn: &Connection, actor: &Actor, id: i64, new_project: Option<i64>) -> WfResult {
    if !actor.is_agent() {
        return Ok(());
    }
    let st = task_state(conn, id)?;
    check_agent_allowed(actor, &st)?;
    if !matches!(st.status.as_str(), "todo" | "progress" | "review") {
        return Err(WfError::Forbidden(format!(
            "An agent can only edit a task in todo, progress or review (this one is in {}).",
            st.status
        )));
    }
    if let Some(p) = new_project {
        let agent: Option<String> =
            conn.query_row("SELECT agent FROM projects WHERE id = ?1", [p], |r| r.get(0)).optional()?;
        if agent.as_deref() == Some(NO_AGENT) {
            return Err(WfError::Forbidden("An agent cannot move a task to a project reserved for humans (agent: none).".into()));
        }
    }
    Ok(())
}

/// Ce qu'implique la modification par un agent du titre, de la description
/// ou des critères d'acceptation d'une tâche (le contenu transmis au prompt
/// des agents) : en todo, la tâche repart en draft pour qu'un humain valide
/// à nouveau la spécification (`true`) ; en progress, seul l'agent qui en
/// détient la prise en charge peut la modifier ; en review, la prochaine
/// étape (approbation ou demande de modifications) est celle d'un humain.
/// Sans effet pour un humain (tout humain peut valider une tâche).
pub fn agent_spec_edit_needs_validation(conn: &Connection, actor: &Actor, id: i64) -> WfResult<bool> {
    if !actor.is_agent() {
        return Ok(false);
    }
    let st = task_state(conn, id)?;
    match st.status.as_str() {
        "todo" => Ok(true),
        "progress" if st.claimed_by != actor.claimer() => Err(WfError::Forbidden(
            "An agent can only change the specification of a task in progress if it holds its claim.".into(),
        )),
        _ => Ok(false),
    }
}

/// Renvoie en draft une tâche todo dont un agent vient de modifier la
/// spécification : elle n'est reprise qu'après une nouvelle validation
/// humaine (draft → todo).
pub fn back_to_draft(conn: &Connection, actor: &Actor, id: i64) -> WfResult {
    let changed = conn.execute(
        "UPDATE tasks SET status = 'draft', claimed_by = '', claimed_until = NULL, approved_sha = '',
                updated_at = datetime('now')
         WHERE id = ?1 AND status = 'todo'",
        [id],
    )?;
    if changed == 0 {
        return Err(WfError::Conflict("The task changed meanwhile; retry.".into()));
    }
    log(conn, id, actor, "move", "todo → draft")?;
    log(
        conn,
        id,
        actor,
        "comment",
        "Specification changed by an agent: back to draft until a human validates it again (draft → todo).",
    )?;
    Ok(())
}

pub const AWAITING_ANSWER_MESSAGE: &str =
    "An agent asked a question on this task: it waits for a human answer before an agent takes it again.";

/// Question bloquante d'un agent sur la tâche qu'il détient (en cours) :
/// consignée au journal (`question`), la tâche repart en todo, libérée, et
/// aucun agent ne la reprend avant la réponse d'un humain
/// (`answer_question`). L'humain est notifié. Réservé aux agents : un
/// humain commente simplement.
pub fn ask_question(conn: &Connection, actor: &Actor, id: i64, body: &str) -> WfResult {
    let st = crate::db::atomic(conn, |conn| ask_question_tx(conn, actor, id, body))?;
    notify::send(
        &format!("Question: #{id} {}", st.title),
        &format!("{}: {}", actor.claimer(), body.trim()),
        &format!("/tasks/{id}/edit"),
    );
    Ok(())
}

fn ask_question_tx(conn: &Connection, actor: &Actor, id: i64, body: &str) -> WfResult<TaskState> {
    if !actor.is_agent() {
        return Err(WfError::Forbidden("Only an agent asks questions; humans comment.".into()));
    }
    let body = body.trim();
    if body.is_empty() {
        return Err(WfError::Invalid("Empty question.".into()));
    }
    let st = task_state(conn, id)?;
    check_agent_allowed(actor, &st)?;
    if st.status != "progress" || st.claimed_by != actor.claimer() {
        return Err(WfError::Conflict(
            "An agent can only ask a question on a task in progress that it holds (claim it first).".into(),
        ));
    }
    log(conn, id, actor, "question", body)?;
    set_status_if_unchanged(conn, actor, id, &st, "todo", "")?;
    conn.execute("UPDATE tasks SET awaiting_answer = 1 WHERE id = ?1", [id])?;
    log(conn, id, actor, "move", "progress → todo")?;
    Ok(st)
}

/// Réponse d'un humain à la question en attente : consignée au journal
/// (`answer`, transmise au prompt du prochain agent), la tâche redevient
/// disponible pour les agents.
pub fn answer_question(conn: &Connection, actor: &Actor, id: i64, body: &str) -> WfResult {
    if actor.is_agent() {
        return Err(WfError::Forbidden("Only a human can answer an agent's question.".into()));
    }
    let body = body.trim();
    if body.is_empty() {
        return Err(WfError::Invalid("Empty answer.".into()));
    }
    crate::db::atomic(conn, |conn| {
        let changed = conn.execute(
            "UPDATE tasks SET awaiting_answer = 0, updated_at = datetime('now') WHERE id = ?1 AND awaiting_answer = 1",
            [id],
        )?;
        if changed == 0 {
            task_state(conn, id)?;
            return Err(WfError::Conflict("No question is waiting for an answer on this task.".into()));
        }
        log(conn, id, actor, "answer", body)?;
        Ok(())
    })
}

/// Nombre de tâches dont une question attend une réponse (badge de la
/// navigation) : celles qu'un agent pourrait reprendre ensuite (draft ou
/// todo ; ailleurs, le drapeau ne bloque rien).
pub const AWAITING_ANSWER_SQL: &str =
    "SELECT COUNT(*) FROM tasks WHERE awaiting_answer = 1 AND status IN ('draft', 'todo')";

fn blocked_message(ids: &[i64]) -> String {
    let list: Vec<String> = ids.iter().map(|i| format!("#{i}")).collect();
    format!("The task is blocked by {} (not done yet).", list.join(", "))
}

/// Suspension des agents (demandée depuis le tableau) : ils finissent leurs
/// tâches en cours et les déploiements continuent, mais aucune tâche todo
/// n'est prise tant qu'elle n'est pas levée.
pub struct Suspension {
    pub by: String,
    pub since: String,
}

pub const SUSPENDED_MESSAGE: &str =
    "Agents are suspended from the board: they finish their current tasks but take no new ones.";

pub fn suspension(conn: &Connection) -> rusqlite::Result<Option<Suspension>> {
    conn.query_row("SELECT suspended_by, since FROM agents_suspension WHERE id = 1", [], |r| {
        Ok(Suspension { by: r.get(0)?, since: r.get(1)? })
    })
    .optional()
}

/// Suspend les agents (sans effet si c'est déjà le cas).
pub fn suspend_agents(conn: &Connection, by: &str) -> rusqlite::Result<()> {
    conn.execute("INSERT OR IGNORE INTO agents_suspension (id, suspended_by) VALUES (1, ?1)", [by])?;
    Ok(())
}

/// Lève la suspension des agents.
pub fn resume_agents(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM agents_suspension", [])?;
    Ok(())
}

/// Ajoute une entrée au journal de la tâche.
pub fn log(conn: &Connection, task_id: i64, actor: &Actor, kind: &str, body: &str) -> rusqlite::Result<()> {
    log_anchored(conn, task_id, actor, kind, body, "")
}

/// Entrée du journal rattachée à un élément des onglets de qualité
/// (`anchor`, voir `quality.rs`).
pub fn log_anchored(
    conn: &Connection,
    task_id: i64,
    actor: &Actor,
    kind: &str,
    body: &str,
    anchor: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO task_log (task_id, user_id, author, agent, kind, body, anchor)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![task_id, actor.user().id, actor.user().username, actor.agent_name(), kind, body, anchor],
    )?;
    Ok(())
}

/// Journal d'une tâche, du plus ancien au plus récent.
pub fn fetch_log(conn: &Connection, task_id: i64) -> rusqlite::Result<Vec<LogEntry>> {
    conn.prepare(
        "SELECT id, author, agent, kind, body, created_at FROM task_log WHERE task_id = ?1 ORDER BY id",
    )?
    .query_map([task_id], |r| {
        let agent: String = r.get(2)?;
        Ok(LogEntry {
            id: r.get(0)?,
            author: r.get(1)?,
            agent: (!agent.is_empty()).then_some(agent),
            kind: r.get(3)?,
            body: r.get(4)?,
            created_at: r.get(5)?,
        })
    })?
    .collect()
}

/// Change l'état d'une tâche. Un agent n'a droit qu'aux transitions de
/// `agent_may_move` et ne peut pas toucher une tâche prise en charge par un
/// autre, ni prendre une tâche `todo` pendant la suspension des agents ;
/// pour faire sortir une tâche de `progress` ou de `deploy`, il doit en
/// détenir la prise en charge (voir `agent_needs_claim`). Un humain peut
/// tout faire. Tout changement d'état libère la prise en charge, sauf quand
/// un agent passe lui-même la tâche en cours. `note` (rapport, erreur…) est
/// ajoutée au journal. L'UPDATE répète l'état et la prise en charge
/// observés : si la tâche a changé entre-temps, Conflict.
pub fn move_task(conn: &Connection, actor: &Actor, id: i64, to: &str, note: Option<&str>) -> WfResult {
    transition(conn, actor, id, to, note, "", None)
}

/// Un agent ne fait sortir une tâche de `progress` (vers review ou todo) ou
/// de `deploy` (vers done ou review) que s'il en détient la prise en charge
/// (`claimed_by` = lui) : celle prise par `claim` / `claim_next`, ou en
/// passant lui-même la tâche de todo à progress. Un bail expiré que
/// personne n'a repris reste le sien (l'UPDATE vérifie que `claimed_by` n'a
/// pas changé). Sans cela, n'importe quel token pourrait clore une tâche
/// approuvée sans la déployer, ou soumettre une tâche passée en cours par
/// un humain.
fn agent_needs_claim(from: &str) -> bool {
    matches!(from, "progress" | "deploy")
}

/// Condition SQL (UPDATE de `tasks`, sans alias) : pour un agent
/// (`?{agent}` vrai), pas de prise en charge active par un autre que `?{me}`.
fn agent_may_take_sql(agent: usize, me: usize) -> String {
    format!(
        "(NOT ?{agent} OR claimed_by = '' OR claimed_by = ?{me} OR claimed_until IS NULL
          OR claimed_until < datetime('now'))"
    )
}

/// Demande de modifications par un humain : la tâche, qui doit être encore
/// en `review`, repart en `todo` avec le retour dans le journal.
pub fn request_changes(conn: &Connection, actor: &Actor, id: i64, body: &str) -> WfResult {
    if actor.is_agent() {
        return Err(WfError::Forbidden("Only a human can request changes.".into()));
    }
    // Retour consigné avant le changement d'état (ordre du journal), annulé
    // si la tâche n'est plus en revue.
    crate::db::atomic(conn, |tx| {
        log(tx, id, actor, "review", &format!("Changes requested: {body}"))?;
        transition(tx, actor, id, "todo", None, "", Some("review"))
    })
}

/// Approbation par un humain : la tâche passe en `deploy` en figeant le
/// commit relu de sa branche (`sha`, None si la tâche n'a pas de branche),
/// consigné dans le journal. Le worker ne déploiera que ce commit.
/// `expect` : état de la tâche vu par l'humain (`review` pour la revue,
/// l'état d'origine pour un déplacement manuel) ; Conflict si elle a changé
/// entre-temps (ex. renvoyée en todo par un autre humain).
pub fn approve(
    conn: &Connection,
    actor: &Actor,
    id: i64,
    sha: Option<&str>,
    comment: &str,
    expect: &str,
) -> WfResult {
    if actor.is_agent() {
        return Err(WfError::Forbidden("Only a human can approve a task.".into()));
    }
    // Changement d'état et entrée « Approved » du journal : tout ou rien.
    crate::db::atomic(conn, |conn| approve_tx(conn, actor, id, sha, comment, expect))
}

fn approve_tx(conn: &Connection, actor: &Actor, id: i64, sha: Option<&str>, comment: &str, expect: &str) -> WfResult {
    let st = task_state(conn, id)?;
    if st.status == "deploy" {
        return Err(WfError::Conflict("The task is already approved.".into()));
    }
    let sha = sha.unwrap_or("");
    if !sha.is_empty() && !is_full_sha(sha) {
        return Err(WfError::Invalid(format!("Invalid commit '{sha}'.")));
    }
    // Un découpage sans branche a produit des tâches, rien à merger ni à
    // publier : l'approbation le termine.
    let to = if st.kind == "breakdown" && sha.is_empty() { "done" } else { "deploy" };
    transition(conn, actor, id, to, None, sha, Some(expect))?;
    let what = if sha.is_empty() { "Approved (no branch)".to_string() } else { format!("Approved commit `{sha}`") };
    let comment = comment.trim();
    let text = if comment.is_empty() { what } else { format!("{what}: {comment}") };
    log(conn, id, actor, "review", &text)?;
    Ok(())
}

/// SHA-1 complet (40 chiffres hexadécimaux) ou SHA-256 (64).
pub fn is_full_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Changement d'état. `approved_sha` est le commit figé de la tâche dans son
/// nouvel état : seule l'approbation en fournit un, tout autre changement
/// d'état l'efface (un commit approuvé n'a de sens qu'en `deploy`).
/// `expect` : état de départ exigé (Conflict sinon). Changement d'état et
/// journal en une transaction ; la notification part après.
fn transition(
    conn: &Connection,
    actor: &Actor,
    id: i64,
    to: &str,
    note: Option<&str>,
    approved_sha: &str,
    expect: Option<&str>,
) -> WfResult {
    let st = crate::db::atomic(conn, |conn| transition_tx(conn, actor, id, to, note, approved_sha, expect))?;
    if st.status != to {
        notify_move(id, &st.title, &st.status, to, actor, note);
    }
    Ok(())
}

/// Corps de `transition` (dans sa transaction) : renvoie l'état observé
/// avant le changement.
fn transition_tx(
    conn: &Connection,
    actor: &Actor,
    id: i64,
    to: &str,
    note: Option<&str>,
    approved_sha: &str,
    expect: Option<&str>,
) -> WfResult<TaskState> {
    if !is_valid_status(to) {
        return Err(WfError::Invalid(format!("Unknown task state '{to}'.")));
    }
    let st = task_state(conn, id)?;
    check_agent_allowed(actor, &st)?;
    if let Some(expect) = expect.filter(|e| *e != st.status) {
        return Err(WfError::Conflict(format!("The task is no longer in {expect} (it is in {}).", st.status)));
    }
    let me = actor.claimer();
    if actor.is_agent() {
        if st.status != to && !agent_may_move(&st.status, to) {
            return Err(WfError::Forbidden(format!(
                "An agent cannot move a task from {} to {to}; this step needs a human.",
                st.status
            )));
        }
        if st.claim_active && st.claimed_by != me {
            return Err(WfError::Conflict(format!("The task is claimed by {}.", st.claimed_by)));
        }
        if st.status != to && agent_needs_claim(&st.status) && st.claimed_by != me {
            return Err(WfError::Conflict(format!(
                "An agent must hold the task's claim to move it from {} to {to}; claim it first.",
                st.status
            )));
        }
        if to == "progress" && !st.blocked_by.is_empty() {
            return Err(WfError::Conflict(blocked_message(&st.blocked_by)));
        }
        if st.status == "todo" && to == "progress" && st.awaiting_answer {
            return Err(WfError::Conflict(AWAITING_ANSWER_MESSAGE.into()));
        }
        // Même règle que `claim` : pendant la suspension, un agent ne prend
        // pas de nouvelle tâche (une tâche déjà en cours reste à lui).
        if st.status == "todo" && to == "progress" && suspension(conn)?.is_some() {
            return Err(WfError::Conflict(SUSPENDED_MESSAGE.into()));
        }
    }
    if st.status != to {
        set_status_if_unchanged(conn, actor, id, &st, to, approved_sha)?;
        log(conn, id, actor, "move", &format!("{} → {to}", st.status))?;
    }
    if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
        log(conn, id, actor, if actor.is_agent() { "report" } else { "comment" }, note)?;
    }
    Ok(st)
}

/// Changement d'état conditionné à l'état et à la prise en charge observés
/// (`st`) : un humain ou un agent qui a agi entre-temps (autre état,
/// nouvelle prise en charge) le fait échouer (Conflict). Pour un agent, la
/// prise en charge observée n'est pas non plus devenue active pour un autre.
fn set_status_if_unchanged(
    conn: &Connection,
    actor: &Actor,
    id: i64,
    st: &TaskState,
    to: &str,
    approved_sha: &str,
) -> WfResult {
    let me = actor.claimer();
    let (claimed_by, ttl) = if actor.is_agent() && to == "progress" {
        (me.as_str(), Some(DEFAULT_CLAIM_MINUTES))
    } else {
        ("", None)
    };
    let changed = conn.execute(
        &format!(
            "UPDATE tasks SET status = ?1, claimed_by = ?2,
                    claimed_until = CASE WHEN ?3 IS NULL THEN NULL
                                         ELSE datetime('now', '+' || ?3 || ' minutes') END,
                    approved_sha = ?6, updated_at = datetime('now')
             WHERE id = ?4 AND status = ?5 AND claimed_by = ?7 AND {}",
            agent_may_take_sql(8, 9)
        ),
        rusqlite::params![to, claimed_by, ttl, id, st.status, approved_sha, st.claimed_by, actor.is_agent(), me],
    )?;
    if changed == 0 {
        return Err(WfError::Conflict("The task changed meanwhile; retry.".into()));
    }
    Ok(())
}

/// Libération conditionnée à l'état et à la prise en charge observés (`st`),
/// comme `set_status_if_unchanged`.
fn clear_claim_if_unchanged(conn: &Connection, actor: &Actor, id: i64, st: &TaskState) -> WfResult {
    let changed = conn.execute(
        &format!(
            "UPDATE tasks SET claimed_by = '', claimed_until = NULL
             WHERE id = ?1 AND status = ?2 AND claimed_by = ?3 AND {}",
            agent_may_take_sql(4, 5)
        ),
        rusqlite::params![id, st.status, st.claimed_by, actor.is_agent(), actor.claimer()],
    )?;
    if changed == 0 {
        return Err(WfError::Conflict("The task changed meanwhile; retry.".into()));
    }
    Ok(())
}

/// Notifie l'humain des étapes qui l'attendent : revue, échec de déploiement.
fn notify_move(id: i64, title: &str, from: &str, to: &str, actor: &Actor, note: Option<&str>) {
    let path = format!("/tasks/{id}/edit");
    if to == "review" && from == "deploy" {
        notify::send(&format!("Deploy failed: #{id} {title}"), note.unwrap_or("See the task log."), &path);
    } else if to == "review" {
        let who = actor.claimer();
        notify::send(
            &format!("To review: #{id} {title}"),
            &format!("{who}: {}", note.unwrap_or("ready for review")),
            &format!("/tasks/{id}/diff"),
        );
    } else if to == "done" && actor.is_agent() {
        notify::send(&format!("Deployed: #{id} {title}"), "The task is done.", &path);
    }
}

fn clamp_ttl(ttl: Option<i64>) -> i64 {
    ttl.unwrap_or(DEFAULT_CLAIM_MINUTES).clamp(1, MAX_CLAIM_MINUTES)
}

/// Prend en charge une tâche (ou renouvelle le bail si on la détient déjà).
/// Une tâche `todo` passe en `progress` ; `progress` (bail expiré d'un agent
/// disparu) et `deploy` restent dans leur état. Renvoie vrai si la tâche
/// vient d'être prise (faux pour un simple renouvellement). Prise en
/// charge et journal en une transaction.
pub fn claim(conn: &Connection, actor: &Actor, id: i64, ttl: Option<i64>, expect: Option<&str>) -> WfResult<bool> {
    crate::db::atomic(conn, |conn| claim_tx(conn, actor, id, ttl, expect))
}

fn claim_tx(conn: &Connection, actor: &Actor, id: i64, ttl: Option<i64>, expect: Option<&str>) -> WfResult<bool> {
    let st = task_state(conn, id)?;
    check_agent_allowed(actor, &st)?;
    if let Some(expect) = expect.filter(|e| *e != st.status) {
        return Err(WfError::Conflict(format!("The task is no longer in {expect} (it is in {}).", st.status)));
    }
    if !matches!(st.status.as_str(), "todo" | "progress" | "deploy") {
        return Err(WfError::Conflict(format!(
            "Only tasks in todo, progress or deploy can be claimed (this one is in {}).",
            st.status
        )));
    }
    let me = actor.claimer();
    if st.claim_active && st.claimed_by != me {
        return Err(WfError::Conflict(format!("The task is claimed by {}.", st.claimed_by)));
    }
    if st.status == "todo" && !st.blocked_by.is_empty() {
        return Err(WfError::Conflict(blocked_message(&st.blocked_by)));
    }
    if st.status == "todo" && actor.is_agent() && suspension(conn)?.is_some() {
        return Err(WfError::Conflict(SUSPENDED_MESSAGE.into()));
    }
    if st.status == "todo" && actor.is_agent() && st.awaiting_answer {
        return Err(WfError::Conflict(AWAITING_ANSWER_MESSAGE.into()));
    }
    let ttl = clamp_ttl(ttl);
    let to = if st.status == "todo" { "progress" } else { st.status.as_str() };
    // Condition répétée dans l'UPDATE : deux agents concurrents ne peuvent
    // pas prendre la même tâche.
    let changed = conn.execute(
        "UPDATE tasks SET status = ?1, claimed_by = ?2,
                claimed_until = datetime('now', '+' || ?3 || ' minutes'),
                updated_at = CASE WHEN status = ?1 THEN updated_at ELSE datetime('now') END
         WHERE id = ?4 AND status = ?5
           AND (claimed_by = '' OR claimed_by = ?2 OR claimed_until IS NULL
                OR claimed_until < datetime('now'))",
        rusqlite::params![to, me, ttl, id, st.status],
    )?;
    if changed == 0 {
        return Err(WfError::Conflict("The task was claimed meanwhile.".into()));
    }
    let newly = !(st.claim_active && st.claimed_by == me);
    if newly {
        log(conn, id, actor, "claim", &format!("Claimed by {me} ({ttl} min lease)"))?;
    }
    if to != st.status {
        log(conn, id, actor, "move", &format!("{} → {to}", st.status))?;
    }
    Ok(newly)
}

/// Libère une tâche : par son détenteur, ou par un humain. Avec `to`, la
/// tâche change aussi d'état (ex. rendue en `todo`).
/// Comme pour `move_task`, l'UPDATE répète l'état et la prise en charge
/// observés (Conflict si un autre a pris la tâche entre-temps). Libération
/// et journal en une transaction.
pub fn release(conn: &Connection, actor: &Actor, id: i64, to: Option<&str>, note: Option<&str>) -> WfResult {
    crate::db::atomic(conn, |conn| release_tx(conn, actor, id, to, note))
}

fn release_tx(conn: &Connection, actor: &Actor, id: i64, to: Option<&str>, note: Option<&str>) -> WfResult {
    let st = task_state(conn, id)?;
    check_agent_allowed(actor, &st)?;
    let me = actor.claimer();
    if actor.is_agent() && st.claim_active && st.claimed_by != me {
        return Err(WfError::Conflict(format!("The task is claimed by {}.", st.claimed_by)));
    }
    if let Some(to) = to.filter(|t| *t != st.status) {
        return move_task(conn, actor, id, to, note);
    }
    clear_claim_if_unchanged(conn, actor, id, &st)?;
    if !st.claimed_by.is_empty() {
        log(conn, id, actor, "claim", &format!("Released (was claimed by {})", st.claimed_by))?;
    }
    if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
        log(conn, id, actor, if actor.is_agent() { "report" } else { "comment" }, note)?;
    }
    Ok(())
}

/// Prend en charge la prochaine tâche disponible, non bloquée, sans prise en
/// charge active. `status` : « todo » (y compris les tâches en cours
/// abandonnées par un agent dont le bail a expiré) ou « deploy ». `projects`
/// vide = tous les projets.
///
/// Ordre :
/// - **todo** : celui de [`crate::order::sort_for_agents`], le même que la
///   colonne todo du tableau : priorité effective (héritée des tâches qui
///   attendent) décroissante, puis la plus ancienne par **création** (plus
///   petit id), pas par arrivée en todo. Une tâche renvoyée par
///   request-changes garde donc son rang : on termine le travail commencé
///   avant d'en entamer un nouveau de même priorité.
/// - **deploy** : priorité propre décroissante, puis ordre d'approbation
///   (passage en deploy, [`STATE_SEQ_SQL`]).
pub fn claim_next(
    conn: &Connection,
    actor: &Actor,
    projects: &[i64],
    status: &str,
    ttl: Option<i64>,
) -> WfResult<Option<i64>> {
    let status_cond = match status {
        "todo" => "(t.status = 'todo' OR (t.status = 'progress' AND t.claimed_by != ''))",
        "deploy" => "t.status = 'deploy'",
        _ => return Err(WfError::Invalid("Only todo or deploy tasks can be claimed.".into())),
    };
    // Agents suspendus : pas de nouveau travail (ni de tâche abandonnée à
    // reprendre) ; les déploiements continuent.
    if status == "todo" && actor.is_agent() && suspension(conn)?.is_some() {
        return Ok(None);
    }
    let project_cond = if projects.is_empty() {
        String::new()
    } else {
        let ids: Vec<String> = projects.iter().map(i64::to_string).collect();
        format!("AND t.project_id IN ({})", ids.join(","))
    };
    // Travail : trié ensuite par `order::sort_for_agents` (voir plus haut).
    let order = if status == "deploy" {
        format!("t.priority DESC, {STATE_SEQ_SQL}, t.id")
    } else {
        "t.id".to_string()
    };
    let sql = format!(
        "SELECT t.id FROM tasks t
         WHERE {status_cond} {project_cond} AND NOT {CLAIM_ACTIVE_SQL} AND t.awaiting_answer = 0
           AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.id = t.project_id AND p.agent = '{NO_AGENT}')
           AND NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks o ON o.id = d.depends_on
                           WHERE d.task_id = t.id AND o.status != 'done')
         ORDER BY {order}"
    );
    let mut ids: Vec<i64> = conn.prepare(&sql)?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    if status == "todo" {
        crate::order::sort_for_agents(conn, &mut ids)?;
    }
    // Un autre agent peut prendre un candidat entre-temps : on passe au suivant.
    for id in ids {
        match claim(conn, actor, id, ttl, None) {
            Ok(_) => return Ok(Some(id)),
            Err(WfError::Conflict(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_app_schema;

    fn setup() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        init_app_schema(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO users (username, email, pass_hash) VALUES ('olivier', 'o@x', 'h');
             INSERT INTO tasks (user_id, title, status, priority) VALUES
                (1, 'low', 'todo', 0), (1, 'high', 'todo', 2), (1, 'draft', 'draft', 3);",
        )
        .unwrap();
        conn
    }

    fn user() -> CurrentUser {
        CurrentUser { id: 1, username: "olivier".into(), is_admin: false, to_review: 0, to_answer: 0, csrf: String::new() }
    }

    fn agent(name: &str) -> Actor {
        Actor::Agent { user: user(), token: name.into() }
    }

    fn status(conn: &Connection, id: i64) -> String {
        conn.query_row("SELECT status FROM tasks WHERE id = ?1", [id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn suspended_agents_take_no_todo_but_finish_and_deploy() {
        let conn = setup();
        let a = agent("claude");
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
        conn.execute("INSERT INTO tasks (user_id, title, status) VALUES (1, 'ship', 'deploy')", []).unwrap();
        suspend_agents(&conn, "olivier").unwrap();
        suspend_agents(&conn, "other").unwrap();
        assert_eq!(suspension(&conn).unwrap().unwrap().by, "olivier");
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), None);
        assert!(matches!(claim(&conn, &a, 1, None, None), Err(WfError::Conflict(m)) if m == SUSPENDED_MESSAGE));
        // Tâche en cours : bail renouvelé ; déploiement : toujours pris.
        assert!(!claim(&conn, &a, 2, None, None).unwrap());
        assert_eq!(claim_next(&conn, &a, &[], "deploy", None).unwrap(), Some(4));
        // Pas de contournement par un changement d'état todo → progress…
        assert!(matches!(move_task(&conn, &a, 1, "progress", None), Err(WfError::Conflict(m)) if m == SUSPENDED_MESSAGE));
        assert_eq!(status(&conn, 1), "todo");
        // … mais la tâche en cours reste à l'agent (reprise, puis revue).
        move_task(&conn, &a, 2, "progress", None).unwrap();
        move_task(&conn, &a, 2, "review", Some("done")).unwrap();
        // Un humain peut toujours prendre une tâche todo.
        assert!(claim(&conn, &Actor::Human(user()), 1, None, None).unwrap());
        resume_agents(&conn).unwrap();
        assert!(suspension(&conn).unwrap().is_none());
    }

    fn log_kinds(conn: &Connection, id: i64) -> Vec<String> {
        conn.prepare("SELECT kind FROM task_log WHERE task_id = ?1 ORDER BY id")
            .unwrap()
            .query_map([id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn awaiting(conn: &Connection) -> i64 {
        conn.query_row(AWAITING_ANSWER_SQL, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_question_parks_the_task_until_a_human_answers() {
        let conn = setup();
        let (a, b, human) = (agent("claude"), agent("pi"), Actor::Human(user()));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
        // Seul le détenteur d'une tâche en cours pose une question.
        assert!(matches!(ask_question(&conn, &b, 2, "Which API?"), Err(WfError::Conflict(_))));
        assert!(matches!(ask_question(&conn, &a, 1, "Which API?"), Err(WfError::Conflict(_))));
        assert!(matches!(ask_question(&conn, &human, 2, "Which API?"), Err(WfError::Forbidden(_))));
        assert!(matches!(ask_question(&conn, &a, 2, "  "), Err(WfError::Invalid(_))));
        ask_question(&conn, &a, 2, "Which API: v1 or v2?").unwrap();
        assert_eq!(status(&conn, 2), "todo");
        let claimed: String = conn.query_row("SELECT claimed_by FROM tasks WHERE id = 2", [], |r| r.get(0)).unwrap();
        assert_eq!(claimed, "");
        assert_eq!(log_kinds(&conn, 2)[2..], ["question", "move"]);
        assert_eq!(awaiting(&conn), 1);
        // Aucun agent ne la reprend : claim_next passe à la suivante.
        assert_eq!(claim_next(&conn, &b, &[], "todo", None).unwrap(), Some(1));
        assert!(matches!(claim(&conn, &a, 2, None, None), Err(WfError::Conflict(m)) if m == AWAITING_ANSWER_MESSAGE));
        assert!(matches!(move_task(&conn, &a, 2, "progress", None), Err(WfError::Conflict(m)) if m == AWAITING_ANSWER_MESSAGE));
        // Réponse : humain seulement, une fois.
        assert!(matches!(answer_question(&conn, &a, 2, "v2"), Err(WfError::Forbidden(_))));
        assert!(matches!(answer_question(&conn, &human, 1, "v2"), Err(WfError::Conflict(_))));
        assert!(matches!(answer_question(&conn, &human, 99, "v2"), Err(WfError::NotFound)));
        answer_question(&conn, &human, 2, "Use v2.").unwrap();
        assert!(matches!(answer_question(&conn, &human, 2, "again"), Err(WfError::Conflict(_))));
        assert_eq!(awaiting(&conn), 0);
        assert_eq!(log_kinds(&conn, 2).last().unwrap(), "answer");
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
    }

    #[test]
    fn approving_a_breakdown_without_branch_finishes_it() {
        let conn = setup();
        let human = Actor::Human(user());
        conn.execute_batch(
            "INSERT INTO tasks (user_id, title, status, kind, spec_ref) VALUES
                (1, 'split', 'review', 'breakdown', 'specs/001-a'),
                (1, 'plan', 'review', 'plan', 'specs/001-a');",
        )
        .unwrap();
        approve(&conn, &human, 4, None, "", "review").unwrap();
        assert_eq!(status(&conn, 4), "done");
        // Une autre tâche sans branche passe en deploy comme avant.
        approve(&conn, &human, 5, None, "", "review").unwrap();
        assert_eq!(status(&conn, 5), "deploy");
    }

    #[test]
    fn claim_next_takes_priority_order_and_is_exclusive() {
        let conn = setup();
        let a = agent("claude");
        let b = agent("pi");
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
        assert_eq!(status(&conn, 2), "progress");
        assert_eq!(claim_next(&conn, &b, &[], "todo", None).unwrap(), Some(1));
        assert_eq!(claim_next(&conn, &b, &[], "todo", None).unwrap(), None);
        // Le bail d'un autre agent est respecté, le sien se renouvelle.
        assert!(matches!(claim(&conn, &b, 2, None, None), Err(WfError::Conflict(_))));
        assert!(!claim(&conn, &a, 2, Some(30), None).unwrap());
        // Bail expiré : la tâche abandonnée redevient disponible.
        conn.execute("UPDATE tasks SET claimed_until = datetime('now', '-1 minute') WHERE id = 2", [])
            .unwrap();
        assert_eq!(claim_next(&conn, &b, &[], "todo", None).unwrap(), Some(2));
    }

    #[test]
    fn agents_cannot_take_human_decisions() {
        let conn = setup();
        let a = agent("claude");
        assert!(matches!(move_task(&conn, &a, 3, "todo", None), Err(WfError::Forbidden(_))));
        claim(&conn, &a, 2, None, None).unwrap();
        move_task(&conn, &a, 2, "review", Some("Done, tests pass.")).unwrap();
        assert_eq!(status(&conn, 2), "review");
        assert!(matches!(move_task(&conn, &a, 2, "deploy", None), Err(WfError::Forbidden(_))));
        // L'humain approuve ; la prise en charge a été libérée au passage en revue.
        move_task(&conn, &Actor::Human(user()), 2, "deploy", None).unwrap();
        let claimed: String = conn.query_row("SELECT claimed_by FROM tasks WHERE id = 2", [], |r| r.get(0)).unwrap();
        assert_eq!(claimed, "");
        let kinds: Vec<String> = fetch_log(&conn, 2).unwrap().into_iter().map(|l| l.kind).collect();
        assert_eq!(kinds, ["claim", "move", "move", "report", "move"]);
        // Renouvellement tardif du bail de l'agent (état attendu « progress ») :
        // refusé, la tâche approuvée reste libre pour le déploiement.
        assert!(matches!(claim(&conn, &a, 2, Some(30), Some("progress")), Err(WfError::Conflict(_))));
        let claimed: String = conn.query_row("SELECT claimed_by FROM tasks WHERE id = 2", [], |r| r.get(0)).unwrap();
        assert_eq!(claimed, "");
    }

    #[test]
    fn agents_ignore_projects_reserved_for_humans() {
        let conn = setup();
        conn.execute_batch(
            "INSERT INTO projects (name, agent) VALUES ('chores', 'none');
             UPDATE tasks SET project_id = 1 WHERE id = 2;",
        )
        .unwrap();
        let a = agent("claude");
        // La tâche 2 (la plus prioritaire) est sautée, et refusée si demandée explicitement.
        assert!(matches!(claim(&conn, &a, 2, None, None), Err(WfError::Forbidden(_))));
        assert!(matches!(move_task(&conn, &a, 2, "progress", None), Err(WfError::Forbidden(_))));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(1));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), None);
        // Un humain garde la main.
        move_task(&conn, &Actor::Human(user()), 2, "progress", None).unwrap();
        assert_eq!(status(&conn, 2), "progress");
    }

    #[test]
    fn claim_next_keeps_rank_of_task_sent_back_by_request_changes() {
        let conn = setup();
        let h = Actor::Human(user());
        // 1 (low) passe en revue puis revient en todo après une nouvelle tâche
        // 4 de même priorité : à priorité égale, la plus ancienne par création.
        conn.execute("UPDATE tasks SET status = 'review' WHERE id = 1", []).unwrap();
        conn.execute("INSERT INTO tasks (user_id, title, status, priority) VALUES (1, 'new low', 'todo', 0)", [])
            .unwrap();
        request_changes(&conn, &h, 1, "fix it").unwrap();
        let a = agent("claude");
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(1));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(4));
    }

    #[test]
    fn claim_next_inherits_priority_from_waiting_tasks() {
        let conn = setup();
        // La tâche 1 (basse) bloque une nouvelle tâche urgente : elle passe avant la 2 (high).
        conn.execute_batch(
            "INSERT INTO tasks (user_id, title, status, priority) VALUES (1, 'urgent', 'todo', 3);
             INSERT INTO task_deps (task_id, depends_on) VALUES (4, 1);",
        )
        .unwrap();
        let a = agent("claude");
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(1));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
    }

    #[test]
    fn blocked_tasks_are_skipped() {
        let conn = setup();
        conn.execute("INSERT INTO task_deps (task_id, depends_on) VALUES (2, 1)", []).unwrap();
        let a = agent("claude");
        assert!(matches!(claim(&conn, &a, 2, None, None), Err(WfError::Conflict(_))));
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(1));
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = 1", []).unwrap();
        assert_eq!(claim_next(&conn, &a, &[], "todo", None).unwrap(), Some(2));
    }

    #[test]
    fn approval_freezes_the_reviewed_commit() {
        let conn = setup();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let approved = |conn: &Connection| -> String {
            conn.query_row("SELECT approved_sha FROM tasks WHERE id = 2", [], |r| r.get(0)).unwrap()
        };
        conn.execute("UPDATE tasks SET status = 'review', branch = 'task/x' WHERE id = 2", []).unwrap();
        let h = Actor::Human(user());
        // Un agent n'approuve pas ; un SHA abrégé ou invalide est refusé.
        assert!(matches!(approve(&conn, &agent("claude"), 2, Some(sha), "", "review"), Err(WfError::Forbidden(_))));
        assert!(matches!(approve(&conn, &h, 2, Some("0123456"), "", "review"), Err(WfError::Invalid(_))));
        assert_eq!(status(&conn, 2), "review");
        approve(&conn, &h, 2, Some(sha), "LGTM", "review").unwrap();
        assert_eq!((status(&conn, 2), approved(&conn)), ("deploy".to_string(), sha.to_string()));
        // Le SHA figure dans l'entrée de journal de l'approbation.
        let last = fetch_log(&conn, 2).unwrap().pop().unwrap();
        assert_eq!((last.kind.as_str(), last.body), ("review", format!("Approved commit `{sha}`: LGTM")));
        assert!(matches!(approve(&conn, &h, 2, Some(sha), "", "review"), Err(WfError::Conflict(_))));
        // Le worker prend la tâche (bail) sans toucher au commit figé.
        claim(&conn, &agent("deployer"), 2, None, Some("deploy")).unwrap();
        assert_eq!(approved(&conn), sha);
        // Échec du déploiement → review : le commit figé n'a plus cours.
        move_task(&conn, &agent("deployer"), 2, "review", Some("Deploy failed")).unwrap();
        assert_eq!(approved(&conn), "");
        // Approbation sans branche (rien à merger), ou déplacement manuel en deploy.
        approve(&conn, &h, 1, None, "", "todo").unwrap();
        assert_eq!(fetch_log(&conn, 1).unwrap().pop().unwrap().body, "Approved (no branch)");
    }

    #[test]
    fn agents_edit_only_open_tasks_outside_human_projects() {
        let conn = setup();
        conn.execute_batch(
            "INSERT INTO projects (name, agent) VALUES ('app', ''), ('chores', 'none');
             UPDATE tasks SET project_id = 1;",
        )
        .unwrap();
        let a = agent("claude");
        let h = Actor::Human(user());
        for (st, ok) in [("draft", false), ("todo", true), ("progress", true), ("review", true), ("deploy", false), ("done", false)] {
            conn.execute("UPDATE tasks SET status = ?1 WHERE id = 1", [st]).unwrap();
            let r = check_agent_may_edit(&conn, &a, 1, Some(1));
            assert_eq!(r.is_ok(), ok, "{st}");
            if !ok {
                assert!(matches!(r, Err(WfError::Forbidden(_))));
            }
            assert!(check_agent_may_edit(&conn, &h, 1, Some(2)).is_ok());
        }
        // Vers un projet réservé aux humains, ou depuis un tel projet.
        assert!(matches!(check_agent_may_edit(&conn, &a, 2, Some(2)), Err(WfError::Forbidden(_))));
        assert!(check_agent_may_edit(&conn, &a, 2, None).is_ok());
        conn.execute("UPDATE tasks SET project_id = 2 WHERE id = 2", []).unwrap();
        assert!(matches!(check_agent_may_edit(&conn, &a, 2, Some(1)), Err(WfError::Forbidden(_))));
        assert!(matches!(check_agent_may_edit(&conn, &a, 2, None), Err(WfError::Forbidden(_))));
    }

    fn claimed_by(conn: &Connection, id: i64) -> String {
        conn.query_row("SELECT claimed_by FROM tasks WHERE id = ?1", [id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn agents_need_the_claim_to_leave_progress_or_deploy() {
        let conn = setup();
        let (a, b) = (agent("claude"), agent("pi"));
        let h = Actor::Human(user());
        // Tâche passée en cours par un humain : aucun agent ne la soumet ni ne la rend.
        move_task(&conn, &h, 1, "progress", None).unwrap();
        for to in ["review", "todo"] {
            assert!(matches!(move_task(&conn, &a, 1, to, None), Err(WfError::Conflict(_))), "{to}");
            assert!(matches!(release(&conn, &a, 1, Some(to), None), Err(WfError::Conflict(_))), "{to}");
        }
        assert_eq!(status(&conn, 1), "progress");
        // Après l'avoir prise (bail), si.
        claim(&conn, &a, 1, None, None).unwrap();
        assert!(matches!(move_task(&conn, &b, 1, "review", None), Err(WfError::Conflict(_))));
        move_task(&conn, &a, 1, "review", None).unwrap();
        // Bail expiré que personne n'a repris : toujours le sien.
        claim(&conn, &a, 2, None, None).unwrap();
        conn.execute("UPDATE tasks SET claimed_until = datetime('now', '-1 minute') WHERE id = 2", []).unwrap();
        assert!(matches!(move_task(&conn, &b, 2, "review", None), Err(WfError::Conflict(_))));
        release(&conn, &a, 2, Some("todo"), None).unwrap();
        assert_eq!(status(&conn, 2), "todo");
        // Tâche approuvée non prise : ni close sans déploiement, ni renvoyée en revue.
        conn.execute("UPDATE tasks SET status = 'deploy', claimed_by = '', claimed_until = NULL WHERE id = 2", [])
            .unwrap();
        for to in ["done", "review"] {
            assert!(matches!(move_task(&conn, &a, 2, to, None), Err(WfError::Conflict(_))), "{to}");
        }
        assert_eq!(status(&conn, 2), "deploy");
        claim(&conn, &a, 2, None, Some("deploy")).unwrap();
        move_task(&conn, &a, 2, "done", Some("Deployed")).unwrap();
        assert_eq!(status(&conn, 2), "done");
    }

    #[test]
    fn moves_and_releases_fail_when_the_claim_changed_meanwhile() {
        let conn = setup();
        let (a, b) = (agent("claude"), agent("pi"));
        let h = Actor::Human(user());
        // Un humain libère la tâche d'un agent disparu…
        claim(&conn, &a, 1, None, None).unwrap();
        conn.execute("UPDATE tasks SET claimed_until = datetime('now', '-1 minute') WHERE id = 1", []).unwrap();
        // … mais un autre agent la reprend avant l'UPDATE (simulé : l'état
        // observé par `release` est celui d'avant la reprise).
        let st = task_state(&conn, 1).unwrap();
        claim(&conn, &b, 1, None, None).unwrap();
        assert!(matches!(clear_claim_if_unchanged(&conn, &h, 1, &st), Err(WfError::Conflict(_))));
        assert_eq!(claimed_by(&conn, 1), "olivier/pi");
        // L'agent dont le bail a expiré ne libère pas la tâche reprise par un autre.
        assert!(matches!(release(&conn, &a, 1, None, None), Err(WfError::Conflict(_))));
        assert_eq!(claimed_by(&conn, 1), "olivier/pi");
        // Libération par son détenteur, puis par un humain (sans prise en charge).
        release(&conn, &b, 1, None, None).unwrap();
        assert_eq!(claimed_by(&conn, 1), "");
        release(&conn, &h, 1, None, None).unwrap();
        // Changement d'état sur un état observé périmé : humain qui passe en
        // cours une tâche qu'un agent vient de prendre, ou agent dont un autre
        // a repris le bail expiré.
        let st = task_state(&conn, 2).unwrap();
        claim(&conn, &a, 2, None, None).unwrap();
        assert!(matches!(set_status_if_unchanged(&conn, &h, 2, &st, "progress", ""), Err(WfError::Conflict(_))));
        conn.execute("UPDATE tasks SET claimed_until = datetime('now', '-1 minute') WHERE id = 2", []).unwrap();
        let st = task_state(&conn, 2).unwrap();
        claim(&conn, &b, 2, None, None).unwrap();
        assert!(matches!(set_status_if_unchanged(&conn, &a, 2, &st, "review", ""), Err(WfError::Conflict(_))));
        assert_eq!(status(&conn, 2), "progress");
    }

    #[test]
    fn review_decisions_need_the_task_still_in_review() {
        let conn = setup();
        let h = Actor::Human(user());
        conn.execute("UPDATE tasks SET status = 'review' WHERE id IN (1, 2)", []).unwrap();
        // Un autre humain a renvoyé la tâche en todo entre-temps : ni
        // approbation (todo → deploy) ni demande de modifications.
        move_task(&conn, &h, 2, "todo", None).unwrap();
        assert!(matches!(approve(&conn, &h, 2, None, "", "review"), Err(WfError::Conflict(_))));
        let before = fetch_log(&conn, 2).unwrap().len();
        assert!(matches!(request_changes(&conn, &h, 2, "fix it"), Err(WfError::Conflict(_))));
        assert_eq!(status(&conn, 2), "todo");
        assert_eq!(fetch_log(&conn, 2).unwrap().len(), before, "feedback rolled back");
        // Un agent ne décide pas de la revue.
        assert!(matches!(request_changes(&conn, &agent("claude"), 1, "x"), Err(WfError::Forbidden(_))));
        request_changes(&conn, &h, 1, "fix it").unwrap();
        assert_eq!(status(&conn, 1), "todo");
        let kinds: Vec<(String, String)> =
            fetch_log(&conn, 1).unwrap().into_iter().map(|l| (l.kind, l.body)).collect();
        assert_eq!(kinds, [("review".into(), "Changes requested: fix it".into()), ("move".into(), "review → todo".into())]);
    }
}
