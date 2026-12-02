//! Actions humaines sur le journal et la revue d'une tâche : commentaire,
//! approbation (review → deploy, le worker publie ensuite), demande de
//! modifications (review → todo, un agent reprend la tâche avec le retour),
//! libération d'une prise en charge.

use crate::auth::CurrentUser;
use crate::board::{redirect_edit, wf_redirect};
use crate::web::{render, AppResult};
use crate::workflow::{self, Actor};
use crate::AppState;
use askama::Template;
use axum::{
    extract::{Extension, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect},
    Form,
};
use rusqlite::OptionalExtension;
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
    if crate::files::task_exists(&conn, id)? {
        workflow::log(&conn, id, &Actor::Human(user), "comment", body)?;
    }
    Ok(redirect_edit(id, f.filter, None))
}

/// État courant d'une tâche (None si elle n'existe pas).
fn status_of(conn: &rusqlite::Connection, id: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT status FROM tasks WHERE id = ?1", [id], |r| r.get(0))
        .optional()
}

/// Approuve la revue : la tâche passe en `deploy` (commentaire optionnel).
pub async fn approve(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Form(f): Form<CommentForm>,
) -> AppResult {
    let conn = state.conn()?;
    if status_of(&conn, id)?.as_deref() != Some("review") {
        return Ok(redirect_edit(id, f.filter, Some("Only a task in review can be approved.")));
    }
    let body = f.body.trim();
    if too_long(body) {
        return Ok(redirect_edit(id, f.filter, Some("The comment is too long.")));
    }
    let actor = Actor::Human(user);
    let text = if body.is_empty() { "Approved".to_string() } else { format!("Approved: {body}") };
    workflow::log(&conn, id, &actor, "review", &text)?;
    if let Err(e) = workflow::move_task(&conn, &actor, id, "deploy", None) {
        return wf_redirect(id, f.filter, e);
    }
    Ok(redirect_edit(id, f.filter, None))
}

/// Demande des modifications : commentaire obligatoire, la tâche repart en
/// `todo` (un agent la reprendra, avec ce retour dans le journal).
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
    let actor = Actor::Human(user);
    workflow::log(&conn, id, &actor, "review", &format!("Changes requested: {body}"))?;
    if let Err(e) = workflow::move_task(&conn, &actor, id, "todo", None) {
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
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    anchor.hash(&mut h);
    format!("{:016x}", h.finish())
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
    if !crate::files::task_exists(&conn, id)? {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    workflow::log_anchored(&conn, id, &Actor::Human(user), "comment", &format!("{context}\n\n{body}"), anchor)?;
    if !htmx {
        return Ok(Redirect::to(&format!("/tasks/{id}/diff")).into_response());
    }
    let notes = quality_notes(&conn, id)?.remove(anchor).unwrap_or_default();
    Ok(render(&QualityNotesTemplate {
        qn_task: id,
        qn_id: dom_id(anchor),
        qn_anchor: anchor.to_string(),
        qn_context: context,
        qn_notes: notes,
        qn_oob: true,
    }))
}
