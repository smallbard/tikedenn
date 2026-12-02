//! Pièces jointes des tâches (BLOB en BDD, 10 Mo max).

use crate::auth::CurrentUser;
use crate::util::urlencode;
use crate::workflow::{self, Actor, WfError, WfResult};
use crate::web::{AppError, AppResult};
use crate::AppState;
use axum::{
    body::Body,
    extract::{multipart::Multipart, Extension, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::{Connection, OptionalExtension};

/// Taille maximale d'une pièce jointe (10 Mo).
pub const MAX_FILE_SIZE: usize = 10 * 1024 * 1024;

/// Longueur maximale du nom d'une pièce jointe (octets).
pub const MAX_FILE_NAME: usize = 255;

/// Nom de pièce jointe acceptable (déjà rogné) : non vide, borné, sans
/// séparateur de chemin.
pub fn valid_file_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_FILE_NAME && !name.contains(['/', '\\'])
}

/// Joint un fichier à une tâche (UI et API) : nom et taille vérifiés, droit
/// d'écriture de l'acteur (`workflow::check_may_write`), enregistrement et
/// entrée du journal dans une transaction. Renvoie l'id du fichier.
pub fn attach_file(conn: &Connection, actor: &Actor, task_id: i64, name: &str, mime: &str, data: &[u8]) -> WfResult<i64> {
    let name = name.trim();
    if !valid_file_name(name) {
        return Err(WfError::Invalid(format!(
            "Invalid file name (1 to {MAX_FILE_NAME} bytes, no / or \\)."
        )));
    }
    if data.len() > MAX_FILE_SIZE {
        return Err(WfError::Invalid("File too large (10 MB maximum).".into()));
    }
    crate::db::atomic(conn, |conn| {
        workflow::check_may_write(conn, actor, task_id)?;
        conn.execute(
            "INSERT INTO files (task_id, name, size, mime, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![task_id, name, data.len() as i64, mime, data],
        )?;
        let file_id = conn.last_insert_rowid();
        workflow::log(conn, task_id, actor, "comment", &format!("Attached file `{name}`"))?;
        Ok(file_id)
    })
}

/// Téléverse un fichier joint sur une tâche (multipart), puis revient sur
/// la page d'édition. La connexion du pool n'est retenue que pour la
/// vérification d'existence et l'INSERT — jamais pendant la lecture du
/// corps (uploads lents).
pub async fn upload_file(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(task_id): Path<i64>,
    mut multipart: Multipart,
) -> AppResult {
    let actor = Actor::Human(user);
    match workflow::check_may_write(&*state.conn()?, &actor, task_id) {
        Ok(()) => {}
        Err(WfError::NotFound) => return Err(AppError::not_found("Task not found.")),
        Err(e) => return crate::board::wf_redirect(task_id, 0, e),
    }
    // Erreur multipart (corps tronqué par la limite de taille, etc.) : ne pas
    // laisser passer comme un upload vide.
    let bad_upload =
        |_| AppError::Http(StatusCode::BAD_REQUEST, "Upload failed (request body too large or malformed).");
    let mut filter = 0i64;
    while let Some(field) = multipart.next_field().await.map_err(bad_upload)? {
        if field.name() == Some("filter") {
            filter = field.text().await.ok().and_then(|t| t.parse().ok()).unwrap_or(0);
            continue;
        }
        let file_name = match field.file_name().map(str::trim) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => continue,
        };
        let mime = field.content_type().unwrap_or("").to_string();
        let data = field.bytes().await.map_err(bad_upload)?;
        if let Err(e) = attach_file(&*state.conn()?, &actor, task_id, &file_name, &mime, &data) {
            return crate::board::wf_redirect(task_id, filter, e);
        }
        // Un seul fichier par formulaire ; le champ `filter` le précède.
        return Ok(Redirect::to(&format!("/tasks/{task_id}/edit?project={filter}")).into_response());
    }
    Err(AppError::Http(StatusCode::UNPROCESSABLE_ENTITY, "No file uploaded."))
}

/// En-tête `Content-Disposition` d'un téléchargement : nom ASCII de repli
/// (`filename=`) + nom exact encodé en UTF-8 (`filename*=`, RFC 6266) — un
/// en-tête http ne peut pas contenir de non-ASCII brut.
fn content_disposition(name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if c == ' ' || (c.is_ascii_graphic() && c != '"' && c != '\\') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
        urlencode(name)
    )
}

/// Téléchargement d'un fichier joint (UI).
pub async fn download_file(State(state): State<AppState>, Path(id): Path<i64>) -> AppResult {
    file_response(&*state.conn()?, id)?.ok_or(AppError::not_found("File not found."))
}

/// Réponse de téléchargement d'un fichier joint (UI et API) ; `None` s'il n'existe pas.
pub fn file_response(conn: &Connection, id: i64) -> rusqlite::Result<Option<Response>> {
    let Some((name, mime, data)): Option<(String, String, Vec<u8>)> = conn
        .query_row(
            "SELECT name, mime, data FROM files WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut resp = Body::from(data).into_response();
    let headers = resp.headers_mut();
    let mime = if mime.is_empty() { "application/octet-stream" } else { &mime };
    if let Ok(hv) = mime.parse() {
        headers.insert(header::CONTENT_TYPE, hv);
    }
    if let Ok(hv) = content_disposition(&name).parse() {
        headers.insert(header::CONTENT_DISPOSITION, hv);
    }
    Ok(Some(resp))
}

/// Supprime un fichier joint. Renvoie du vide (htmx remplace le `<li>`).
pub async fn delete_file(State(state): State<AppState>, Path(id): Path<i64>) -> AppResult {
    state.conn()?.execute("DELETE FROM files WHERE id = ?1", [id])?;
    Ok("".into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_is_ascii_with_utf8_name() {
        let h = content_disposition("résumé \"v2\".pdf");
        assert!(h.is_ascii());
        assert_eq!(
            h,
            "attachment; filename=\"r_sum_ _v2_.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9%20%22v2%22.pdf"
        );
        assert!(axum::http::HeaderValue::from_str(&h).is_ok());
    }
}
