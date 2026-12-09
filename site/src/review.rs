//! Actions humaines sur le journal et la revue d'une tâche : commentaire,
//! approbation (review → deploy au commit relu, le worker publie ensuite), demande de
//! modifications (review → todo, un agent reprend la tâche avec le retour),
//! libération d'une prise en charge, réponse à la question d'un agent.

use crate::auth::CurrentUser;
use crate::board::{redirect_edit, wf_redirect};
use crate::tasks::{fetch_task_with_token, is_safe_branch, TaskRow};
use crate::git_diff;
use crate::projects::is_safe_repo_url;
use crate::web::{render, AppError, AppResult};
use crate::workflow::{self, Actor, WfError};
use crate::AppState;
use askama::Template;
use tikedenn_common::is_base_branch;
use axum::{
    extract::{Extension, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect},
    Form,
};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
pub struct CommentForm {
    #[serde(default)]
    body: String,
    #[serde(default)]
    filter: i64,
}

/// Longueur maximale d'une entrée du journal (caractères).
pub const MAX_LOG_BODY: usize = 20_000;

fn too_long(body: &str) -> bool {
    body.chars().count() > MAX_LOG_BODY
}

/// Ajoute un commentaire au journal de la tâche.
pub async fn add_comment(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<CommentForm>,
) -> AppResult {
    let body = f.body.trim();
    if body.is_empty() || too_long(body) {
        return Ok(redirect_edit(id, f.filter, Some("A comment must be 1 to 20000 characters.")));
    }
    let conn = state.conn()?;
    let actor = Actor::Human(user);
    let logged = crate::db::atomic(&conn, |conn| {
        workflow::check_may_write(conn, &actor, id)?;
        workflow::log(conn, id, &actor, "comment", body)?;
        Ok(())
    });
    match logged {
        Ok(()) | Err(WfError::NotFound) => Ok(redirect_edit(id, f.filter, None)),
        Err(e) => wf_redirect(id, f.filter, e),
    }
}

/// Réponse d'un humain à la question bloquante d'un agent : consignée au
/// journal, la tâche redevient disponible pour les agents.
pub async fn answer(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<CommentForm>,
) -> AppResult {
    let body = f.body.trim();
    if body.is_empty() || too_long(body) {
        return Ok(redirect_edit(id, f.filter, Some("An answer must be 1 to 20000 characters.")));
    }
    match workflow::answer_question(&*state.conn()?, &Actor::Human(user), id, body) {
        Ok(()) => Ok(redirect_edit(id, f.filter, None)),
        Err(e) => wf_redirect(id, f.filter, e),
    }
}

/// État courant d'une tâche (None si elle n'existe pas).
fn status_of(conn: &rusqlite::Connection, id: i64) -> Result<Option<String>, AppError> {
    match workflow::task_status(conn, id) {
        Ok(s) => Ok(Some(s)),
        Err(WfError::NotFound) => Ok(None),
        Err(WfError::Db(e)) => Err(e.into()),
        Err(e) => Err(AppError::Internal(e.message())),
    }
}

#[derive(Deserialize)]
pub struct ApproveForm {
    #[serde(default)]
    body: String,
    #[serde(default)]
    filter: i64,
    /// Commit affiché au relecteur (page du diff) ; vide depuis la page de
    /// la tâche (la tête de la branche à cet instant est alors approuvée).
    #[serde(default)]
    sha: String,
}

/// Approuve une tâche (passage en `deploy`, par un humain) en figeant le
/// commit de sa branche sur le dépôt distant : le worker ne déploiera que
/// lui. `seen` : commit relu (page du diff) — refus si la branche a bougé
/// depuis. Sert à l'approbation de la revue comme aux déplacements manuels
/// vers « To deploy ». `expect` : état de la tâche vu par l'humain (refus
/// si elle a changé d'état entre-temps).
pub async fn approve_task(
    state: &AppState,
    user: &CurrentUser,
    id: i64,
    seen: &str,
    comment: &str,
    expect: &str,
) -> Result<Result<(), WfError>, AppError> {
    // Connexion rendue au pool avant le fetch (qui peut durer).
    let task = fetch_task_with_token(&*state.conn()?, user.id, id)?;
    let sha = match head_of(&task).await {
        Ok(sha) => sha,
        Err(msg) => return Ok(Err(WfError::Conflict(format!("Cannot approve: {msg}")))),
    };
    let seen = seen.trim();
    if !seen.is_empty() && sha.as_deref() != Some(seen) {
        let now = sha.as_deref().map_or("nowhere".to_string(), |s| format!("`{s}`"));
        return Ok(Err(WfError::Conflict(format!(
            "The branch moved since the diff was displayed (reviewed `{seen}`, now at {now}): \
             reload the diff and review the new commits before approving."
        ))));
    }
    let conn = state.conn()?;
    Ok(workflow::approve(&conn, &Actor::Human(user.clone()), id, sha.as_deref(), comment, expect))
}

/// Commit actuel de la branche de la tâche sur le dépôt distant (None si la
/// tâche n'a pas de branche : rien à merger).
async fn head_of(task: &TaskRow) -> Result<Option<String>, String> {
    let branch = task.branch.trim().to_string();
    if branch.is_empty() {
        return Ok(None);
    }
    if !is_safe_branch(&branch) {
        return Err("invalid branch name.".into());
    }
    let project = task.project.as_ref().ok_or("the task has a branch but no project (git repository).")?;
    if is_base_branch(&branch, &project.default_branch) {
        return Err(format!(
            "the task branch `{branch}` is the base branch of the project: nothing to review or merge. \
             Set a dedicated branch on the task."
        ));
    }
    let repo_url = project.git_repo.trim().to_string();
    if !is_safe_repo_url(&repo_url) {
        return Err("the project has no valid git repository.".into());
    }
    let (project_id, token) = (project.id, project.token.trim().to_string());
    tokio::task::spawn_blocking(move || git_diff::branch_head(project_id, &repo_url, &branch, &token))
        .await
        .unwrap_or_else(|e| Err(format!("git task failed: {e}")))
        .map(Some)
}

/// Approuve la revue : la tâche passe en `deploy` (commentaire optionnel),
/// au commit relu.
pub async fn approve(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<ApproveForm>,
) -> AppResult {
    if status_of(&*state.conn()?, id)?.as_deref() != Some("review") {
        return Ok(redirect_edit(id, f.filter, Some("Only a task in review can be approved.")));
    }
    let body = f.body.trim();
    if too_long(body) {
        return Ok(redirect_edit(id, f.filter, Some("The comment is too long.")));
    }
    if let Err(e) = approve_task(&state, &user, id, &f.sha, body, "review").await? {
        return wf_redirect(id, f.filter, e);
    }
    Ok(redirect_edit(id, f.filter, None))
}

/// Demande des modifications : commentaire obligatoire, la tâche repart en
/// `todo` (un agent la reprendra, avec ce retour dans le journal), si elle
/// est encore en revue.
pub async fn request_changes(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<CommentForm>,
) -> AppResult {
    let conn = state.conn()?;
    if status_of(&conn, id)?.as_deref() != Some("review") {
        return Ok(redirect_edit(id, f.filter, Some("Only a task in review can be sent back.")));
    }
    let body = f.body.trim();
    if body.is_empty() || too_long(body) {
        return Ok(redirect_edit(id, f.filter, Some("Explain which changes are needed.")));
    }
    if let Err(e) = workflow::request_changes(&conn, &Actor::Human(user), id, body) {
        return wf_redirect(id, f.filter, e);
    }
    Ok(redirect_edit(id, f.filter, None))
}

/// Libère la prise en charge d'une tâche (agent bloqué ou disparu).
pub async fn release(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<CommentForm>,
) -> AppResult {
    let conn = state.conn()?;
    if let Err(e) = workflow::release(&conn, &Actor::Human(user), id, None, None) {
        return wf_redirect(id, f.filter, e);
    }
    Ok(redirect_edit(id, f.filter, None))
}

/// Commentaire de revue rattaché à un élément des onglets de qualité.
#[derive(Clone, Debug)]
pub struct Note {
    pub id: i64,
    pub author: String,
    pub agent: Option<String>,
    /// Commentaire seul (sans la ligne de contexte enregistrée au journal).
    pub body: String,
    pub created_at: String,
}

/// Commentaires de qualité d'une tâche, par élément (`anchor`).
pub fn quality_notes(conn: &rusqlite::Connection, task_id: i64) -> rusqlite::Result<HashMap<String, Vec<Note>>> {
    let mut out: HashMap<String, Vec<Note>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, author, agent, body, created_at, anchor FROM task_log
         WHERE task_id = ?1 AND anchor <> '' ORDER BY id",
    )?;
    let rows = stmt.query_map([task_id], |r| {
        let agent: String = r.get(2)?;
        let body: String = r.get(3)?;
        // Le journal contient « contexte\n\ncommentaire » (lisible par les agents).
        let body = body.split_once("\n\n").map_or(body.clone(), |(_, b)| b.to_string());
        Ok((
            r.get::<_, String>(5)?,
            Note { id: r.get(0)?, author: r.get(1)?, agent: (!agent.is_empty()).then_some(agent), body, created_at: r.get(4)? },
        ))
    })?;
    for row in rows {
        let (anchor, note) = row?;
        out.entry(anchor).or_default().push(note);
    }
    Ok(out)
}

/// Fragment des commentaires d'un élément des onglets de qualité
/// (inclus dans la page de diff, renvoyé seul après un ajout via htmx).
#[derive(Template)]
#[template(path = "quality_notes.html")]
pub struct QualityNotesTemplate {
    /// Pour le jeton CSRF du formulaire du fragment.
    pub user: Option<CurrentUser>,
    pub qn_task: i64,
    pub qn_id: String,
    pub qn_anchor: String,
    pub qn_context: String,
    pub qn_notes: Vec<Note>,
    /// Met aussi à jour le compteur de la ligne du tableau (réponse htmx).
    pub qn_oob: bool,
}

/// Identifiant HTML stable d'un élément de qualité (d'après son ancre).
pub fn dom_id(anchor: &str) -> String {
    format!("{:016x}", crate::util::fnv64(anchor.as_bytes()))
}

/// Réécrit les ancres de l'ancien format rattachées par
/// `QualityReport::attach_notes` (couples ancienne, nouvelle ancre).
pub fn migrate_anchors(conn: &rusqlite::Connection, task_id: i64, pairs: &[(String, String)]) -> rusqlite::Result<()> {
    for (old, new) in pairs {
        conn.execute(
            "UPDATE task_log SET anchor = ?3 WHERE task_id = ?1 AND anchor = ?2",
            rusqlite::params![task_id, old, new],
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct QualityNoteForm {
    #[serde(default)]
    anchor: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    body: String,
}

/// Ajoute un commentaire de revue sur un élément de qualité (fonction
/// complexe, bloc dupliqué) : entrée `comment` du journal précédée de la
/// localisation, pour que l'agent sache de quoi il s'agit.
pub async fn add_quality_note(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<QualityNoteForm>,
) -> AppResult {
    let anchor = f.anchor.trim();
    let context = f.context.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = f.body.trim();
    let htmx = headers.contains_key("hx-request");
    let invalid = body.is_empty()
        || too_long(body)
        || anchor.is_empty()
        || anchor.len() > 1000
        || context.is_empty()
        || context.len() > 2000;
    if invalid {
        if htmx {
            return Ok((StatusCode::UNPROCESSABLE_ENTITY, "A comment must be 1 to 20000 characters.").into_response());
        }
        return Ok(Redirect::to(&format!("/tasks/{id}/diff")).into_response());
    }
    let conn = state.conn()?;
    if status_of(&conn, id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    workflow::log_anchored(&conn, id, &Actor::Human(user.clone()), "comment", &format!("{context}\n\n{body}"), anchor)?;
    if !htmx {
        return Ok(Redirect::to(&format!("/tasks/{id}/diff")).into_response());
    }
    let notes = quality_notes(&conn, id)?.remove(anchor).unwrap_or_default();
    Ok(render(&QualityNotesTemplate {
        user: Some(user),
        qn_task: id,
        qn_id: dom_id(anchor),
        qn_anchor: anchor.to_string(),
        qn_context: context,
        qn_notes: notes,
        qn_oob: true,
    }))
}
