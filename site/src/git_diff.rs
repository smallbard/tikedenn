//! Diff de la branche d'une tâche vs la branche de base du projet : clone en
//! cache du dépôt git du projet (git2), diff d'arbres depuis le point de
//! divergence, rendu par fichier. C'est la page de revue humaine : cartes
//! récapitulatives puis onglets « Complexity », « Duplicated code »
//! (`quality.rs`), « Security (SAST) » (`sast.rs`) et le diff lui-même.

use crate::auth::CurrentUser;
use crate::diff_jobs::{self, Progress, Registry, Stage};
use crate::highlight;
use crate::quality::{self, QualityReport};
use crate::sast;
use crate::tasks::{fetch_task_with_token, is_safe_branch, TaskRow};
use crate::projects::{fetch_url, is_https_url, is_safe_repo_url};
use crate::web::{render, AppResult};
use crate::AppState;
use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use git2::{Cred, DiffFlags, FetchOptions, FetchPrune, Oid, Patch, RemoteCallbacks, Repository, TreeWalkMode, TreeWalkResult};
use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Une ligne d'un diff unifié.
pub struct DiffLine {
    /// "add" | "del" | "ctx" | "hdr" (en-tête `@@ … @@` d'un hunk) | "eof"
    /// (marqueur « \\ No newline at end of file »).
    pub kind: &'static str,
    /// Contenu HTML de la ligne, échappé et coloré si possible.
    pub html: String,
    /// Numéro dans la nouvelle version (lignes ajoutées et de contexte) :
    /// cible des liens des onglets de qualité.
    pub new_no: Option<u32>,
}

/// Un fichier modifié, avec ses lignes de diff.
pub struct DiffFile {
    pub path: String,
    pub added: usize,
    pub deleted: usize,
    pub binary: bool,
    /// Verrou de dépendances ou fichier généré : replié par défaut.
    pub generated: bool,
    /// Diff non affiché car trop gros (message expliquant la limite).
    pub too_large: Option<String>,
    pub lines: Vec<DiffLine>,
}

/// Erreur du calcul de diff : statut HTTP de la page et message affiché.
/// Les erreurs dues au dépôt ou à la tâche (branche non poussée, base
/// introuvable, authentification, serveur git injoignable) ne sont pas des
/// 500 : 404 / 422 / 502 avec un message explicite.
#[derive(Debug)]
pub struct DiffError {
    pub status: StatusCode,
    pub message: String,
}

impl DiffError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        DiffError { status, message: message.into() }
    }
}

/// Erreur interne (lecture du dépôt en cache…) : 500.
impl From<String> for DiffError {
    fn from(message: String) -> Self {
        DiffError::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

#[derive(Template)]
#[template(path = "task_diff.html")]
pub struct TaskDiffTemplate {
    pub user: Option<CurrentUser>,
    pub task: TaskRow,
    /// Branche de base réellement utilisée (main, master…).
    pub base: String,
    /// Commit de la branche affiché : l'approbation depuis cette page porte
    /// sur lui (refusée si la branche a bougé entre-temps). Vide en erreur.
    pub head_sha: String,
    pub files: Vec<DiffFile>,
    /// Cartes et onglets de qualité (absents en cas d'erreur).
    pub quality: Option<QualityReport>,
    pub error: Option<String>,
    /// Filtre projet du tableau à préserver (formulaires de revue).
    pub filter: i64,
}

impl TaskDiffTemplate {
    /// Commit affiché, abrégé (12 caractères).
    pub fn short_head(&self) -> &str {
        self.head_sha.get(..12).unwrap_or(&self.head_sha)
    }

    /// Fichiers du diff sous le dossier de la spec de la tâche (index dans
    /// `files`, chemin) : à relire en premier.
    pub fn spec_files(&self) -> Vec<(usize, &str)> {
        let spec = self.task.spec_ref.trim_end_matches('/');
        if spec.is_empty() {
            return vec![];
        }
        let prefix = format!("{spec}/");
        self.files
            .iter()
            .enumerate()
            .filter(|(_, f)| f.path.starts_with(&prefix))
            .map(|(i, f)| (i, f.path.as_str()))
            .collect()
    }

    /// Une tâche specify / plan dont la branche ne touche pas sa spec : son
    /// livrable manque.
    pub fn spec_missing(&self) -> bool {
        matches!(self.task.kind.as_str(), "specify" | "plan")
            && !self.task.spec_ref.is_empty()
            && !self.files.is_empty()
            && self.spec_files().is_empty()
    }
}

/// Trouve la première ref existante parmi `pairs` (nom affiché, ref) et renvoie
/// son commit.
fn find_commit_named<'a>(
    repo: &'a Repository,
    pairs: &[(&str, &str)],
) -> Option<(String, git2::Commit<'a>)> {
    pairs.iter().find_map(|(name, refname)| {
        let commit = repo.find_reference(refname).ok()?.peel_to_commit().ok()?;
        Some((name.to_string(), commit))
    })
}

/// Versions colorées (avant, après) d'un fichier, indexées par numéro de
/// ligne − 1 ; vides si le langage est inconnu.
#[derive(Default)]
struct Colored {
    old: Vec<String>,
    new: Vec<String>,
}

/// Résultat de [`patch_lines`] : lignes affichées, lignes ajoutées (numéro,
/// texte), nombre de lignes supprimées.
type PatchLines = (Vec<DiffLine>, Vec<(usize, String)>, usize);

/// Lignes d'un patch texte, lignes ajoutées (numéro dans la nouvelle
/// version, texte) et nombre de lignes supprimées. Sans `render`, seules les
/// lignes ajoutées et le décompte sont produits (diff trop gros pour être
/// affiché, mais encore analysé).
fn patch_lines(
    patch: &Patch,
    colored: &Colored,
    render: bool,
) -> Result<PatchLines, String> {
    let mut lines = vec![];
    let mut added = vec![];
    let mut deleted = 0;
    for h in 0..patch.num_hunks() {
        let (hunk, num_lines) = patch
            .hunk(h)
            .map_err(|e| format!("Could not read a diff hunk: {e}"))?;
        if render {
            let header = String::from_utf8_lossy(hunk.header());
            lines.push(DiffLine { kind: "hdr", html: highlight::escape(header.trim_end()), new_no: None });
        }
        for l in 0..num_lines {
            let line = patch
                .line_in_hunk(h, l)
                .map_err(|e| format!("Could not read a diff line: {e}"))?;
            let kind = match line.origin() {
                '+' => {
                    if let Some(n) = line.new_lineno() {
                        let text = String::from_utf8_lossy(line.content()).trim_end_matches(['\n', '\r']).to_string();
                        added.push((n as usize, text));
                    }
                    "add"
                }
                '-' => {
                    deleted += 1;
                    "del"
                }
                ' ' => "ctx",
                // Fin de fichier sans saut de ligne (des deux côtés, ajouté
                // ou retiré) : libgit2 donne « \n\\ No newline…\n ».
                '=' | '>' | '<' => "eof",
                _ => continue,
            };
            if !render {
                continue;
            }
            let pick = |v: &[String], n: Option<u32>| n.and_then(|n| colored_line(v, n)).cloned();
            let text = String::from_utf8_lossy(line.content());
            let html = match kind {
                "del" => pick(&colored.old, line.old_lineno()),
                // Sans le « \n » de tête : pas de ligne vide en trop.
                "eof" => Some(highlight::escape(text.trim())),
                _ => pick(&colored.new, line.new_lineno()),
            }
            .unwrap_or_else(|| highlight::escape(text.trim_end()));
            let new_no = if kind == "add" || kind == "ctx" { line.new_lineno() } else { None };
            lines.push(DiffLine { kind, html, new_no });
        }
    }
    Ok((lines, added, deleted))
}

/// Ligne `n` (à partir de 1) d'une version colorée ; `None` hors bornes,
/// y compris pour `n == 0`.
fn colored_line(v: &[String], n: u32) -> Option<&String> {
    v.get((n as usize).checked_sub(1)?)
}

/// Octets de sources coloriés au plus par affichage du diff.
const HIGHLIGHT_BUDGET: usize = 2 * 1024 * 1024;
/// Taille maximale du patch d'un fichier affiché ; au-delà, « diff too
/// large » (un fichier généré de 50 Mo ne doit pas produire une page géante).
const DIFF_FILE_MAX_BYTES: usize = 512 * 1024;
/// Taille totale maximale des patchs affichés sur la page.
const DIFF_TOTAL_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Au-delà, le patch d'un fichier non affiché n'est pas non plus analysé
/// (sécurité) : seul le nombre de lignes est donné.
const DIFF_ANALYZED_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Taille lisible (Kio / Mio).
fn human_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{} KiB", bytes.div_ceil(1024))
    }
}

/// Le patch d'un fichier (`size` octets) est-il affiché, sachant qu'il reste
/// `remaining` octets pour la page ? Sinon, message « diff too large ».
fn display_limit(size: usize, remaining: usize) -> Option<String> {
    if size > DIFF_FILE_MAX_BYTES {
        Some(format!(
            "Diff too large to display ({}, limit {} per file).",
            human_size(size),
            human_size(DIFF_FILE_MAX_BYTES)
        ))
    } else if size > remaining {
        Some(format!(
            "Diff too large to display: the page limit ({} for the whole diff) is reached.",
            human_size(DIFF_TOTAL_MAX_BYTES)
        ))
    } else {
        None
    }
}

/// Colore les deux versions d'un fichier, jusqu'à la dernière ligne que le
/// patch affiche.
fn colorize(repo: &Repository, patch: &Patch, path: &str, delta: &git2::DiffDelta, budget: &mut usize) -> Colored {
    let (mut last_old, mut last_new) = (0, 0);
    for h in 0..patch.num_hunks() {
        if let Ok((hunk, _)) = patch.hunk(h) {
            last_old = last_old.max(hunk.old_start() + hunk.old_lines());
            last_new = last_new.max(hunk.new_start() + hunk.new_lines());
        }
    }
    let mut side = |file: git2::DiffFile, upto: u32| -> Vec<String> {
        if file.id().is_zero() || upto == 0 {
            return vec![];
        }
        let Ok(blob) = repo.find_blob(file.id()) else { return vec![] };
        let len = blob.content().len();
        if blob.is_binary() || len > *budget || len > highlight::MAX_FILE_BYTES {
            return vec![];
        }
        let Ok(text) = std::str::from_utf8(blob.content()) else { return vec![] };
        *budget -= len;
        highlight::highlight_lines(path, text, upto as usize).unwrap_or_default()
    };
    Colored { old: side(delta.old_file(), last_old), new: side(delta.new_file(), last_new) }
}

/// Taille maximale d'un fichier analysé (qualité).
const QUALITY_MAX_FILE: usize = 512 * 1024;
/// Volume du reste du dépôt lu pour chercher les doublons.
const QUALITY_CORPUS_BYTES: usize = 8 * 1024 * 1024;
/// Répertoires ignorés pour la duplication (dépendances, générés).
const QUALITY_SKIPPED_DIRS: &[&str] =
    &["node_modules", "vendor", "target", "dist", "build", "third_party", ".git", "__pycache__", ".venv"];

/// Texte d'un blob s'il est lisible et de taille raisonnable.
fn blob_text(repo: &Repository, id: Oid) -> Option<String> {
    if id.is_zero() {
        return None;
    }
    let blob = repo.find_blob(id).ok()?;
    if blob.is_binary() || blob.content().len() > QUALITY_MAX_FILE {
        return None;
    }
    String::from_utf8(blob.content().to_vec()).ok()
}

/// Fichiers du dépôt (version de la branche) dans les langages des fichiers
/// modifiés, hors fichiers modifiés : corpus où chercher les doublons.
/// Renvoie aussi si le budget a tronqué le corpus.
fn quality_corpus(repo: &Repository, tree: &git2::Tree, changed: &[quality::Changed]) -> (Vec<quality::Source>, bool) {
    let langs: HashSet<quality::Lang> = changed.iter().filter_map(|c| quality::lang_of(&c.path)).collect();
    let skip: HashSet<&str> = changed.iter().map(|c| c.path.as_str()).collect();
    if langs.is_empty() {
        return (vec![], false);
    }
    let mut entries: Vec<(String, Oid)> = vec![];
    let _ = tree.walk(TreeWalkMode::PreOrder, |dir, entry| {
        let name = entry.name().unwrap_or("");
        if entry.kind() == Some(git2::ObjectType::Tree) {
            return if QUALITY_SKIPPED_DIRS.contains(&name) { TreeWalkResult::Skip } else { TreeWalkResult::Ok };
        }
        let path = format!("{dir}{name}");
        if entry.kind() == Some(git2::ObjectType::Blob)
            && quality::lang_of(&path).is_some_and(|l| langs.contains(&l))
            && !skip.contains(path.as_str())
        {
            entries.push((path, entry.id()));
        }
        TreeWalkResult::Ok
    });
    // Priorité aux fichiers voisins des fichiers modifiés.
    let dirs: HashSet<&str> = changed.iter().map(|c| c.path.rsplit_once('/').map_or("", |d| d.0)).collect();
    entries.sort_by_key(|(p, _)| (!dirs.contains(p.rsplit_once('/').map_or("", |d| d.0)), p.clone()));
    let (mut out, mut budget, mut truncated) = (vec![], QUALITY_CORPUS_BYTES, false);
    for (path, id) in entries {
        let Some(text) = blob_text(repo, id) else { continue };
        if text.len() > budget {
            truncated = true;
            break;
        }
        budget -= text.len();
        out.push(quality::Source { path, text });
    }
    (out, truncated)
}

/// Lignes de contexte autour d'un constat de sécurité.
const FINDING_CONTEXT: usize = 4;

/// Extraits de code colorés des éléments des onglets de qualité (affichés
/// quand on déplie leur ligne).
fn fill_excerpts(
    q: &mut QualityReport,
    sources: &HashMap<String, (String, HashSet<usize>)>,
    others: &[quality::Source],
) {
    let none = HashSet::new();
    let others: HashMap<&str, &str> = others.iter().map(|o| (o.path.as_str(), o.text.as_str())).collect();
    let lookup = |path: &str| {
        sources
            .get(path)
            .map(|(t, a)| (t.as_str(), a))
            .or_else(|| others.get(path).map(|t| (*t, &none)))
    };
    let mut ex = highlight::Excerpts::new(HIGHLIGHT_BUDGET);
    for f in &mut q.functions {
        if let Some((text, added)) = lookup(&f.path) {
            f.code = ex.excerpt(&f.path, text, f.start, f.end, added, None);
        }
    }
    for d in &mut q.duplicates {
        for loc in std::iter::once(&mut d.here).chain(d.others.iter_mut()) {
            if let Some((text, added)) = lookup(&loc.path) {
                loc.code = ex.excerpt(&loc.path, text, loc.start, loc.end, added, None);
            }
        }
    }
    for f in &mut q.findings {
        if let Some((text, added)) = lookup(&f.path) {
            let start = f.line.saturating_sub(FINDING_CONTEXT);
            f.code = ex.excerpt(&f.path, text, start, f.line + FINDING_CONTEXT, added, Some(f.line));
            // Le secret reste masqué dans l'extrait aussi.
            if let (Some(masked), Some(l)) = (&f.masked_line, f.code.iter_mut().find(|l| l.mark)) {
                l.html = highlight::escape(masked);
            }
        }
    }
}

/// Diff calculé : base utilisée, fichiers, rapport de qualité.
pub struct BranchDiff {
    base: String,
    /// Commit de la branche affiché (figé si la revue l'approuve).
    head: String,
    files: Vec<DiffFile>,
    quality: QualityReport,
}

/// Répertoire des clones en cache (un dépôt nu par projet), réutilisés d'un
/// affichage de diff à l'autre : seul un `fetch` incrémental est refait.
/// Fixé au démarrage par `init_cache_root`.
static CACHE_ROOT: OnceLock<PathBuf> = OnceLock::new();

fn cache_root() -> Result<&'static FsPath, String> {
    CACHE_ROOT.get().map(PathBuf::as_path).ok_or_else(|| "The git cache directory is not initialized.".into())
}

/// Choisit et prépare le répertoire du cache git : `GIT_CACHE_DIR`, sinon
/// `git-cache` à côté de la base `app_db`. Jamais sous `/tmp` par défaut : un
/// autre utilisateur local pourrait y créer le chemin avant le service.
pub fn init_cache_root(app_db: &FsPath) -> std::io::Result<PathBuf> {
    let root = match std::env::var_os("GIT_CACHE_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => default_cache_root(app_db),
    };
    prepare_private_dir(&root)?;
    Ok(CACHE_ROOT.get_or_init(|| root).clone())
}

/// `git-cache` dans le répertoire de la base.
fn default_cache_root(app_db: &FsPath) -> PathBuf {
    match app_db.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join("git-cache"),
        _ => PathBuf::from("git-cache"),
    }
}

/// Crée `dir` en 0700 (parents créés au besoin) ou vérifie celui qui existe :
/// un vrai répertoire (pas un lien symbolique) dont on est propriétaire —
/// le `chmod` 0700 échoue sinon — et que personne d'autre ne peut lire.
fn prepare_private_dir(dir: &FsPath) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is not a directory (symbolic link or file)",
            dir.display()
        )));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        std::io::Error::new(e.kind(), format!("cannot restrict {} to mode 0700 (not its owner?): {e}", dir.display()))
    })
}

/// Verrou par projet : deux diffs simultanés ne fetchent pas le même cache.
/// Il ne couvre que le fetch et la lecture des refs : les objets lus ensuite
/// (arbres, blobs) ne sont jamais supprimés par un fetch concurrent.
fn project_lock(project_id: i64) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<Option<HashMap<i64, Arc<Mutex<()>>>>> = Mutex::new(None);
    let mut guard = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(HashMap::new).entry(project_id).or_default().clone()
}

/// Délai de connexion au serveur git.
const GIT_CONNECT_TIMEOUT_MS: i32 = 15_000;
/// Délai d'inactivité (lecture / écriture) du serveur git : un remote muet
/// ne bloque pas le verrou du projet ni un thread du pool bloquant.
const GIT_SERVER_TIMEOUT_MS: i32 = 30_000;
/// Durée maximale d'un fetch, même si le serveur envoie des données au
/// compte-gouttes.
const FETCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// Délais réseau de libgit2 (options globales), fixés une fois avant le
/// premier fetch.
fn init_git_timeouts() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: appelé une seule fois, avant tout fetch de ce processus
        // (seul usage réseau de libgit2).
        unsafe {
            if let Err(e) = git2::opts::set_server_connect_timeout_in_milliseconds(GIT_CONNECT_TIMEOUT_MS) {
                eprintln!("[tikedenn] libgit2: délai de connexion non fixé: {e}");
            }
            if let Err(e) = git2::opts::set_server_timeout_in_milliseconds(GIT_SERVER_TIMEOUT_MS) {
                eprintln!("[tikedenn] libgit2: délai serveur non fixé: {e}");
            }
        }
    });
}

/// Message (et statut) d'un fetch échoué : erreur du serveur git ou du
/// réseau, donc 502 et non 500.
fn fetch_error(repo_url: &str, e: &git2::Error, deadline_hit: bool) -> DiffError {
    let message = if deadline_hit {
        format!("Fetching {repo_url} took too long (over {} s).", FETCH_DEADLINE.as_secs())
    } else {
        match e.code() {
            git2::ErrorCode::Auth => format!(
                "Authentication failed for {repo_url}: check the project's access token ({e})."
            ),
            git2::ErrorCode::Timeout => format!("The git server {repo_url} did not respond in time ({e})."),
            _ if e.class() == git2::ErrorClass::Http && e.message().contains("401") => format!(
                "Authentication failed for {repo_url}: check the project's access token ({e})."
            ),
            _ => format!("Could not fetch {repo_url}: {e}"),
        }
    };
    DiffError::new(StatusCode::BAD_GATEWAY, message)
}

/// Ouvre (ou crée) le dépôt nu en cache du projet, avec `origin` pointant
/// vers `repo_url`.
fn open_cache(path: &FsPath, repo_url: &str) -> Result<Repository, String> {
    let repo = match Repository::open_bare(path) {
        Ok(r) => r,
        Err(_) => {
            let _ = std::fs::remove_dir_all(path);
            Repository::init_bare(path).map_err(|e| format!("Could not initialize the clone: {e}"))?
        }
    };
    let same_url = repo
        .find_remote("origin")
        .ok()
        .and_then(|r| r.url().ok().map(|u| u == repo_url))
        .unwrap_or(false);
    if !same_url {
        let _ = repo.remote_delete("origin");
        repo.remote("origin", repo_url)
            .map_err(|e| format!("Could not add the remote {repo_url}: {e}"))?;
    }
    Ok(repo)
}

/// Met à jour (fetch) le clone en cache du projet. `token` : token
/// optionnel de l'utilisateur, utilisé en authentification http(s) (dépôts
/// privés GitHub/GitLab/Gitea). Le fetch est refait à chaque fois (et doit
/// réussir) : le cache ne donne jamais accès à un dépôt privé sans token
/// valide. L'appelant tient le verrou du projet (`project_lock`).
fn fetch_cache(
    project_id: i64,
    repo_url: &str,
    token: &str,
    progress: Option<&Progress>,
) -> Result<Repository, DiffError> {
    // SSRF : l'hôte (après résolution DNS) ne doit pas être interne, même si
    // l'URL a été saisie avant ce contrôle ou si le DNS a changé depuis.
    // git2 n'a que le transport https : URL ssh convertie (hébergeurs connus)
    // ou refusée avec un message explicite.
    let repo_url = &fetch_url(repo_url).map_err(|m| DiffError::new(StatusCode::UNPROCESSABLE_ENTITY, m))?;
    crate::repo_guard::check_repo_host_blocking(repo_url)
        .map_err(|m| DiffError::new(StatusCode::UNPROCESSABLE_ENTITY, m))?;
    init_git_timeouts();
    let repo = open_cache(&cache_root()?.join(format!("project-{project_id}")), repo_url)?;
    {
        let mut remote = repo
            .find_remote("origin")
            .map_err(|e| format!("Could not open the remote: {e}"))?;
        let mut opts = FetchOptions::new();
        opts.prune(FetchPrune::On);
        // Pas de redirection vers un autre hôte (qui échapperait au contrôle SSRF).
        opts.follow_redirects(git2::RemoteRedirect::None);
        let mut cbs = RemoteCallbacks::new();
        // Token uniquement sur https : jamais en clair sur http://.
        if is_https_url(repo_url) && !token.is_empty() {
            let tok = token.to_string();
            // N'importe quel pseudo fonctionne avec les tokens GitHub / GitLab / Gitea ;
            // le token sert de mot de passe (basic auth https).
            cbs.credentials(move |_url, _username, _allowed_types| {
                Cred::userpass_plaintext("x-access-token", &tok)
            });
        }
        // Avancement du téléchargement (objets reçus puis deltas indexés) ;
        // renvoyer false interrompt le fetch (annulation ou délai dépassé).
        let started = std::time::Instant::now();
        let deadline_hit = std::cell::Cell::new(false);
        cbs.transfer_progress(|stats| {
            if started.elapsed() > FETCH_DEADLINE {
                deadline_hit.set(true);
                return false;
            }
            let Some(progress) = progress else { return true };
            let total = stats.total_objects() + stats.total_deltas();
            if total > 0 {
                let done = stats.received_objects() + stats.indexed_deltas();
                progress.set(Stage::Fetching, done as f32 / total as f32);
            }
            !progress.is_cancelled()
        });
        opts.remote_callbacks(cbs);
        let fetched = remote.fetch(&["+refs/heads/*:refs/remotes/origin/*"], Some(&mut opts), None);
        drop(opts);
        fetched.map_err(|e| match progress {
            Some(p) if p.is_cancelled() => DiffError::from(diff_jobs::CANCELLED.to_string()),
            _ => fetch_error(repo_url, &e, deadline_hit.get()),
        })?;
    }
    Ok(repo)
}

/// Commit (SHA complet) sur lequel pointe `branch` dans le dépôt distant,
/// après un fetch du clone en cache : c'est le commit figé à l'approbation.
pub fn branch_head(project_id: i64, repo_url: &str, branch: &str, token: &str) -> Result<String, String> {
    let lock = project_lock(project_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let repo = fetch_cache(project_id, repo_url, token, None).map_err(|e| e.message)?;
    let (_, head) = find_commit_named(&repo, &[(branch, &format!("refs/remotes/origin/{branch}"))])
        .ok_or_else(|| branch_missing(branch).message)?;
    Ok(head.id().to_string())
}

/// Clone en cache du projet, mis à jour (fetch), pour lire des fichiers du
/// dépôt (page des specs) : mêmes contrôles (SSRF, https) et même verrou que
/// le diff. Les objets lus ensuite ne sont jamais supprimés par un fetch
/// concurrent (voir `project_lock`).
pub fn fetch_project_repo(project_id: i64, repo_url: &str, token: &str) -> Result<Repository, DiffError> {
    let lock = project_lock(project_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    fetch_cache(project_id, repo_url, token, None)
}

/// Branche de base du clone en cache : `base_pref`, ou main puis master.
/// Renvoie son nom et son commit.
pub fn base_commit<'r>(repo: &'r Repository, base_pref: &str) -> Option<(String, git2::Commit<'r>)> {
    let preferred = format!("refs/remotes/origin/{base_pref}");
    let bases: Vec<(&str, &str)> = if base_pref.is_empty() {
        vec![("main", "refs/remotes/origin/main"), ("master", "refs/remotes/origin/master")]
    } else {
        vec![(base_pref, preferred.as_str())]
    };
    find_commit_named(repo, &bases)
}

/// Commit d'une branche du dépôt distant dans le clone en cache.
pub fn branch_commit<'r>(repo: &'r Repository, branch: &str) -> Option<git2::Commit<'r>> {
    find_commit_named(repo, &[(branch, &format!("refs/remotes/origin/{branch}"))]).map(|(_, c)| c)
}

fn branch_missing(branch: &str) -> DiffError {
    DiffError::new(
        StatusCode::NOT_FOUND,
        format!("Branch '{branch}' not found in the repository (not pushed yet?)."),
    )
}

/// Fetch du clone en cache puis lecture des refs, sous le verrou du projet
/// (relâché au retour) : dépôt, nom de la base, point de divergence et
/// commit de la branche.
fn fetch_and_resolve(
    params: &DiffParams,
    progress: &Progress,
) -> Result<(Repository, String, Oid, Oid), DiffError> {
    let DiffParams { project_id, repo_url, branch, base_pref, token } = params;
    let (branch, base_pref) = (branch.as_str(), base_pref.as_str());
    let lock = project_lock(*project_id);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    progress.check()?;
    progress.set(Stage::Fetching, 0.0);
    let repo = fetch_cache(*project_id, repo_url, token, Some(progress))?;
    progress.check()?;
    let (base, base_oid, head_oid) = {
        let (base, base_commit) = base_commit(&repo, base_pref).ok_or_else(|| {
            DiffError::new(
                StatusCode::NOT_FOUND,
                if base_pref.is_empty() {
                    "Base branch not found (main / master).".to_string()
                } else {
                    format!("Base branch '{base_pref}' not found.")
                },
            )
        })?;
        let head_commit = branch_commit(&repo, branch).ok_or_else(|| branch_missing(branch))?;
        // Point de divergence : les commits arrivés sur la base depuis ne
        // polluent pas le diff.
        let base_oid = repo.merge_base(base_commit.id(), head_commit.id()).unwrap_or(base_commit.id());
        (base, base_oid, head_commit.id())
    };
    Ok((repo, base, base_oid, head_oid))
}

/// Met à jour le clone en cache du projet et calcule le diff de `branch`
/// depuis son point de divergence avec la branche de base (`base_pref`, ou
/// main puis master) — comme la vue « three-dot » des forges.
/// Renvoie (nom de la base, commit de la branche, fichiers).
/// `progress` est tenu à jour à chaque étape et consulté pour l'annulation
/// (fetch interrompu, puis vérification entre deux fichiers ou étapes).
fn compute_branch_diff(params: &DiffParams, progress: &Progress) -> Result<BranchDiff, DiffError> {
    // Verrou du projet relâché ici : coloration, qualité et SAST n'en ont
    // pas besoin.
    let (repo, base, base_oid, head_oid) = fetch_and_resolve(params, progress)?;
    progress.set(Stage::Diffing, 0.0);
    let (base_tree, head_tree) = read_trees(&repo, base_oid, head_oid)?;
    let diff = repo
        .diff_tree_to_tree(Some(&base_tree), Some(&head_tree), None)
        .map_err(|e| format!("Could not compute the diff: {e}"))?;
    let (files, quality) = collect_diff(&repo, &diff, &head_tree, progress)?;
    progress.set(Stage::Done, 1.0);
    Ok(BranchDiff { base, head: head_oid.to_string(), files, quality })
}

/// Rendu de chaque fichier du diff puis analyses (qualité, SAST) des lignes
/// ajoutées ; `head_tree` fournit le corpus des doublons.
fn collect_diff(
    repo: &Repository,
    diff: &git2::Diff,
    head_tree: &git2::Tree,
    progress: &Progress,
) -> Result<(Vec<DiffFile>, QualityReport), DiffError> {
    let mut acc = DiffCollector::new();
    let total = diff.deltas().len().max(1);
    for (idx, delta) in diff.deltas().enumerate() {
        progress.check()?;
        progress.set(Stage::Diffing, idx as f32 / total as f32);
        acc.add_file(repo, diff, idx, &delta)?;
    }
    progress.check()?;
    let quality = acc.analyze(repo, head_tree, progress)?;
    Ok((acc.files, quality))
}

/// Arbres du point de divergence et du commit de la branche.
fn read_trees(repo: &Repository, base_oid: Oid, head_oid: Oid) -> Result<(git2::Tree<'_>, git2::Tree<'_>), DiffError> {
    let head_commit = repo.find_commit(head_oid).map_err(|e| format!("Could not read the branch commit: {e}"))?;
    let base_commit = repo.find_commit(base_oid).map_err(|e| format!("Could not read the merge base: {e}"))?;
    let base_tree = base_commit
        .tree()
        .map_err(|e| format!("Could not read the base tree: {e}"))?;
    let head_tree = head_commit
        .tree()
        .map_err(|e| format!("Could not read the branch tree: {e}"))?;
    Ok((base_tree, head_tree))
}

/// Accumule, fichier par fichier, le rendu du diff et les entrées des
/// analyses de qualité et SAST.
struct DiffCollector {
    files: Vec<DiffFile>,
    /// Volume total colorié, pour garder un affichage rapide sur un gros diff.
    budget: usize,
    /// Volume restant pour les patchs affichés.
    display_left: usize,
    changed: Vec<quality::Changed>,
    sast_input: Vec<sast::AddedLines>,
    /// Fichiers trop gros pour être analysés (signalés dans la carte SAST).
    too_large_files: Vec<sast::SkippedItem>,
    /// Nouvelle version et lignes ajoutées des fichiers modifiés : extraits de
    /// code des lignes dépliées des onglets de qualité.
    sources: HashMap<String, (String, HashSet<usize>)>,
}

impl DiffCollector {
    fn new() -> Self {
        DiffCollector {
            files: vec![],
            budget: HIGHLIGHT_BUDGET,
            display_left: DIFF_TOTAL_MAX_BYTES,
            changed: vec![],
            sast_input: vec![],
            too_large_files: vec![],
            sources: HashMap::new(),
        }
    }

    /// Rend le fichier `idx` du diff et enregistre ses lignes ajoutées.
    fn add_file(&mut self, repo: &Repository, diff: &git2::Diff, idx: usize, delta: &git2::DiffDelta) -> Result<(), DiffError> {
        let path = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "?".to_string());
        let generated = sast::generated_file(&path);
        // Binaire, ou patch texte indisponible : on n'affiche pas le contenu.
        let patch = match Patch::from_diff(diff, idx) {
            Ok(Some(p)) if !delta.flags().contains(DiffFlags::BINARY) => p,
            _ => {
                let file = DiffFile { path, added: 0, deleted: 0, binary: true, generated, too_large: None, lines: vec![] };
                self.files.push(file);
                return Ok(());
            }
        };
        let Some(((lines, added, deleted), too_large)) = self.render_patch(repo, &patch, &path, delta, generated)? else {
            return Ok(());
        };
        let added_count = added.len();
        if !added.is_empty() {
            self.record_added(repo, &path, delta, added);
        }
        self.files.push(DiffFile { path, added: added_count, deleted, binary: false, generated, too_large, lines });
        Ok(())
    }

    /// Lignes d'un patch texte (voir [`patch_lines`]) et raison pour laquelle
    /// il n'est pas affiché. `None` si le patch est trop gros même pour être
    /// analysé : le fichier est alors déjà ajouté, sans contenu.
    fn render_patch(
        &mut self,
        repo: &Repository,
        patch: &Patch,
        path: &str,
        delta: &git2::DiffDelta,
        generated: bool,
    ) -> Result<Option<(PatchLines, Option<String>)>, DiffError> {
        let size = patch.size(true, true, false);
        let too_large = display_limit(size, self.display_left);
        let lines = if too_large.is_none() {
            self.display_left -= size;
            let colored = colorize(repo, patch, path, delta, &mut self.budget);
            patch_lines(patch, &colored, true)?
        } else if size <= DIFF_ANALYZED_MAX_BYTES {
            // Non affiché, mais ses lignes ajoutées restent analysées.
            patch_lines(patch, &Colored::default(), false)?
        } else {
            let (_, adds, dels) = patch.line_stats().map_err(|e| format!("Could not count the diff lines: {e}"))?;
            let file_index = self.files.len();
            if adds > 0 {
                self.too_large_files.push(sast::SkippedItem { path: path.to_string(), file_index, line: 0 });
            }
            let path = path.to_string();
            self.files.push(DiffFile { path, added: adds, deleted: dels, binary: false, generated, too_large, lines: vec![] });
            return Ok(None);
        };
        Ok(Some((lines, too_large)))
    }

    /// Entrées qualité, SAST et extraits d'un fichier ayant des lignes
    /// ajoutées. La nouvelle version n'est lue qu'une fois.
    fn record_added(&mut self, repo: &Repository, path: &str, delta: &git2::DiffDelta, added: Vec<(usize, String)>) {
        let file_index = self.files.len();
        let added_nos: HashSet<usize> = added.iter().map(|(n, _)| *n).collect();
        let new_text = blob_text(repo, delta.new_file().id());
        if quality::lang_of(path).is_some() {
            self.changed.push(quality::Changed {
                path: path.to_string(),
                file_index,
                old_text: blob_text(repo, delta.old_file().id()),
                new_text: new_text.clone(),
                added: added_nos.clone(),
            });
        }
        let ignored = new_text.as_deref().is_some_and(sast::file_ignored);
        if let Some(text) = new_text {
            self.sources.insert(path.to_string(), (text, added_nos));
        }
        self.sast_input.push(sast::AddedLines { path: path.to_string(), file_index, lines: added, ignored });
    }

    /// Analyses de qualité (complexité, doublons) puis SAST, et extraits de
    /// code des lignes signalées.
    fn analyze(&mut self, repo: &Repository, head_tree: &git2::Tree, progress: &Progress) -> Result<QualityReport, DiffError> {
        progress.set(Stage::Quality, 0.0);
        let (others, truncated) = quality_corpus(repo, head_tree, &self.changed);
        let mut quality = quality::analyze(&self.changed, &others, truncated);
        progress.check()?;
        progress.set(Stage::Security, 0.0);
        (quality.findings, quality.findings_total, quality.sast_skipped) = sast::scan(&self.sast_input);
        for item in std::mem::take(&mut self.too_large_files) {
            quality.sast_skipped.add(sast::REASON_TOO_LARGE, true, item);
        }
        fill_excerpts(&mut quality, &self.sources, &others);
        Ok(quality)
    }
}

/// Ce qu'il faut pour calculer le diff d'une tâche.
struct DiffParams {
    project_id: i64,
    repo_url: String,
    branch: String,
    base_pref: String,
    token: String,
}

/// Paramètres du diff de la tâche, ou l'erreur à afficher (statut, message)
/// si la tâche n'a pas de branche ou de dépôt valides.
fn diff_params(task: &TaskRow) -> Result<DiffParams, (StatusCode, &'static str)> {
    let branch = task.branch.trim().to_string();
    if branch.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            "No branch associated with this task. Edit the task to set a branch.",
        ));
    }
    if !is_safe_branch(&branch) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "Invalid branch name."));
    }
    let Some(project) = task.project.as_ref() else {
        return Err((StatusCode::NOT_FOUND, "This task has no project — the diff needs a git repository."));
    };
    let repo_url = project.git_repo.trim().to_string();
    if !is_safe_repo_url(&repo_url) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "The project has no valid git repository."));
    }
    if let Err(msg) = fetch_url(&repo_url) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, msg));
    }
    Ok(DiffParams {
        project_id: project.id,
        repo_url,
        branch,
        base_pref: project.default_branch.trim().to_string(),
        token: project.token.trim().to_string(),
    })
}

/// Calcul du diff hors des threads du runtime async (fetch réseau + diff
/// bloquants).
async fn compute_blocking(params: DiffParams, progress: Arc<Progress>) -> Result<BranchDiff, DiffError> {
    tokio::task::spawn_blocking(move || compute_branch_diff(&params, &progress))
        .await
        .unwrap_or_else(|e| Err(format!("Diff task failed: {e}").into()))
}

/// Calculs de diff lancés depuis la fenêtre de progression.
fn jobs() -> &'static Registry<Result<BranchDiff, DiffError>> {
    static JOBS: OnceLock<Registry<Result<BranchDiff, DiffError>>> = OnceLock::new();
    JOBS.get_or_init(Registry::default)
}

#[derive(Deserialize)]
pub struct DiffQuery {
    /// Calcul déjà fait par la fenêtre de progression.
    job: Option<String>,
}

/// Page du diff entre la branche de la tâche et la branche de base, avec le
/// panneau de revue (approuver / demander des modifications) si la tâche
/// attend une revue. Avec `?job=`, reprend le diff calculé en arrière-plan
/// (sinon, ou s'il n'est plus disponible, le calcule).
pub async fn task_diff_page(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Query(q): Query<DiffQuery>,
) -> AppResult {
    // Connexion rendue au pool avant le clone (qui peut durer).
    let task = fetch_task_with_token(&*state.conn()?, user.id, id)?;
    let page = |task: TaskRow, result: Result<BranchDiff, DiffError>| -> Response {
        let (status, base, head_sha, files, quality, error) = match result {
            Ok(d) => (StatusCode::OK, d.base, d.head, d.files, Some(d.quality), None),
            Err(e) => (e.status, String::new(), String::new(), vec![], None, Some(e.message)),
        };
        let filter = task.project_id_or_zero();
        let mut resp = render(&TaskDiffTemplate {
            user: Some(user.clone()),
            filter,
            task,
            base,
            head_sha,
            files,
            quality,
            error,
        });
        *resp.status_mut() = status;
        resp
    };

    let params = match diff_params(&task) {
        Ok(p) => p,
        Err((status, msg)) => return Ok(page(task, Err(DiffError::new(status, msg)))),
    };
    let done = q.job.as_deref().and_then(|job| jobs().take(job, user.id, task.id));
    let result = match done {
        Some(r) => r,
        None => compute_blocking(params, Arc::new(Progress::default())).await,
    };
    // Commentaires de revue déjà posés sur les éléments de qualité.
    let result = match result {
        Ok(mut d) => {
            let conn = state.conn()?;
            let migrated = d.quality.attach_notes(crate::review::quality_notes(&conn, task.id)?);
            // Anciennes ancres (`DefaultHasher`) réécrites au format stable.
            if let Err(e) = crate::review::migrate_anchors(&conn, task.id, &migrated) {
                eprintln!("[tikedenn] migration des ancres de la tâche #{}: {e}", task.id);
            }
            Ok(d)
        }
        Err(e) => Err(e),
    };
    Ok(page(task, result))
}

/// Lance le calcul du diff en arrière-plan : `{"job": id}`, ou `{"job":
/// null}` si la tâche n'a pas de diff possible (la page affiche alors
/// l'erreur directement).
pub async fn start_diff_job(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> AppResult {
    let task = fetch_task_with_token(&*state.conn()?, user.id, id)?;
    let Ok(params) = diff_params(&task) else {
        return Ok(Json(json!({ "job": null })).into_response());
    };
    let (job_id, job) = jobs().start(user.id, task.id);
    tokio::spawn(async move {
        let result = compute_blocking(params, job.progress.clone()).await;
        job.finish(result);
    });
    Ok(Json(json!({ "job": job_id })).into_response())
}

/// Avancement d'un calcul : étape, pourcentage, terminé ou non. 404 si le
/// calcul est inconnu (expiré, annulé ou d'un autre utilisateur).
pub async fn diff_job_status(
    Extension(user): Extension<CurrentUser>,
    Path((id, job)): Path<(i64, String)>,
) -> Response {
    let Some(job) = jobs().get(&job, user.id, id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let done = job.is_done();
    let stage = if done { Stage::Done } else { job.progress.stage() };
    let percent = if done { 100 } else { job.progress.percent() };
    Json(json!({ "stage": stage.label(), "percent": percent, "done": done })).into_response()
}

/// Annule un calcul (bouton Cancel de la fenêtre, ou page quittée).
pub async fn cancel_diff_job(
    Extension(user): Extension<CurrentUser>,
    Path((id, job)): Path<(i64, String)>,
) -> StatusCode {
    jobs().cancel(&job, user.id, id);
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cache_root_is_next_to_the_database() {
        assert_eq!(default_cache_root(FsPath::new("/srv/data/app.sqlite")), PathBuf::from("/srv/data/git-cache"));
        assert_eq!(default_cache_root(FsPath::new("app.sqlite")), PathBuf::from("git-cache"));
    }

    #[test]
    fn private_dir_is_created_0700_and_symlinks_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("tkd-git-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("data/git-cache");
        prepare_private_dir(&dir).unwrap();
        let mode = |p: &FsPath| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        // Répertoire existant trop ouvert : ramené à 0700.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        prepare_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        // Lien symbolique (squatting) : refusé, la cible n'est pas touchée.
        let target = base.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(prepare_private_dir(&link).is_err());
        assert_eq!(mode(&target), 0o755);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn display_limits() {
        assert_eq!(display_limit(1000, DIFF_TOTAL_MAX_BYTES), None);
        assert_eq!(display_limit(DIFF_FILE_MAX_BYTES, DIFF_FILE_MAX_BYTES), None);
        let per_file = display_limit(DIFF_FILE_MAX_BYTES + 1, DIFF_TOTAL_MAX_BYTES).unwrap();
        assert!(per_file.starts_with("Diff too large"), "{per_file}");
        assert!(per_file.contains("512 KiB per file"), "{per_file}");
        let total = display_limit(2000, 1000).unwrap();
        assert!(total.contains("page limit (4.0 MiB"), "{total}");
        assert_eq!(human_size(50 * 1024 * 1024), "50.0 MiB");
        assert_eq!(human_size(1), "1 KiB");
    }

    #[test]
    fn fetch_errors_are_bad_gateway() {
        let auth = git2::Error::new(git2::ErrorCode::Auth, git2::ErrorClass::Http, "denied");
        let e = fetch_error("https://h/r", &auth, false);
        assert_eq!(e.status, StatusCode::BAD_GATEWAY);
        assert!(e.message.contains("Authentication failed"), "{}", e.message);
        let timeout = git2::Error::new(git2::ErrorCode::Timeout, git2::ErrorClass::Net, "timed out");
        assert!(fetch_error("https://h/r", &timeout, false).message.contains("did not respond in time"));
        let other = git2::Error::from_str("boom");
        assert!(fetch_error("https://h/r", &other, true).message.contains("took too long"));
        assert_eq!(fetch_error("https://h/r", &other, false).status, StatusCode::BAD_GATEWAY);
        assert_eq!(DiffError::from("x".to_string()).status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(branch_missing("b").status, StatusCode::NOT_FOUND);
    }

    /// Patch d'un fichier passant de `old` à `new` dans un dépôt nu jetable.
    fn with_patch(old: &str, new: &str, f: impl FnOnce(&Patch)) {
        let dir = std::env::temp_dir().join(format!("tkd-git-diff-test-{}-{}", std::process::id(), old.len()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = Repository::init_bare(&dir).unwrap();
        let tree = |text: &str| {
            let blob = repo.blob(text.as_bytes()).unwrap();
            let mut b = repo.treebuilder(None).unwrap();
            b.insert("a.txt", blob, 0o100644).unwrap();
            repo.find_tree(b.write().unwrap()).unwrap()
        };
        let (t1, t2) = (tree(old), tree(new));
        let diff = repo.diff_tree_to_tree(Some(&t1), Some(&t2), None).unwrap();
        let patch = Patch::from_diff(&diff, 0).unwrap().unwrap();
        f(&patch);
        drop(diff);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_lines_without_render_keeps_analysis() {
        with_patch("a\nb\n", "a\nc\nd\n", |patch| {
            let (lines, added, deleted) = patch_lines(patch, &Colored::default(), true).unwrap();
            assert!(!lines.is_empty());
            assert_eq!((added.len(), deleted), (2, 1));
            let (lines, added2, deleted2) = patch_lines(patch, &Colored::default(), false).unwrap();
            assert!(lines.is_empty());
            assert_eq!(added2, added);
            assert_eq!(deleted2, 1);
            assert!(patch.size(true, true, false) > 0);
        });
    }

    #[test]
    fn patch_lines_hunk_headers_and_eof_markers() {
        let old: String = (1..=30).map(|i| format!("  l{i}\n")).collect();
        let new = old.replace("  l2\n", "  L2\n").replace("  l28\n", "  L28\n") + "  end";
        with_patch(&old, &new, |patch| {
            let (lines, _, _) = patch_lines(patch, &Colored::default(), true).unwrap();
            let hdrs: Vec<_> = lines.iter().filter(|l| l.kind == "hdr").collect();
            assert_eq!(hdrs.len(), 2);
            assert_eq!(lines[0].kind, "hdr");
            assert!(hdrs.iter().all(|l| l.html.starts_with("@@ -") && l.html.contains(" @@") && l.new_no.is_none()));
            let eof: Vec<_> = lines.iter().filter(|l| l.kind == "eof").collect();
            assert_eq!(eof.len(), 1);
            assert_eq!(eof[0].html, "\\ No newline at end of file");
            assert!(eof[0].new_no.is_none());
            // L'indentation des lignes de contexte est conservée.
            assert!(lines.iter().any(|l| l.kind == "ctx" && l.html == "  l1"));
        });
    }

    /// Dépôt nu jetable (supprimé au `drop`) où l'on écrit des arbres.
    struct TestRepo {
        dir: PathBuf,
        repo: Repository,
    }

    impl TestRepo {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tkd-git-diff-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let repo = Repository::init_bare(&dir).unwrap();
            TestRepo { dir, repo }
        }

        /// Arbre contenant exactement `files` (chemin, contenu).
        fn tree(&self, files: &[(&str, &[u8])]) -> git2::Tree<'_> {
            let mut index = git2::Index::new().unwrap();
            for (path, content) in files {
                let id = self.repo.blob(content).unwrap();
                let t = git2::IndexTime::new(0, 0);
                index
                    .add(&git2::IndexEntry {
                        ctime: t,
                        mtime: t,
                        dev: 0,
                        ino: 0,
                        mode: 0o100644,
                        uid: 0,
                        gid: 0,
                        file_size: content.len() as u32,
                        id,
                        flags: 0,
                        flags_extended: 0,
                        path: path.as_bytes().to_vec(),
                    })
                    .unwrap();
            }
            self.repo.find_tree(index.write_tree_to(&self.repo).unwrap()).unwrap()
        }

        /// Fichiers et rapport de qualité du diff `base` → `head`, avec
        /// détection des renommages si `renames`.
        fn collect(&self, base: &[(&str, &[u8])], head: &[(&str, &[u8])], renames: bool) -> (Vec<DiffFile>, QualityReport) {
            let (t1, t2) = (self.tree(base), self.tree(head));
            let mut diff = self.repo.diff_tree_to_tree(Some(&t1), Some(&t2), None).unwrap();
            if renames {
                diff.find_similar(Some(git2::DiffFindOptions::new().renames(true))).unwrap();
            }
            collect_diff(&self.repo, &diff, &t2, &Progress::default()).unwrap()
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn file<'a>(files: &'a [DiffFile], path: &str) -> &'a DiffFile {
        files.iter().find(|f| f.path == path).unwrap_or_else(|| panic!("{path} absent du diff"))
    }

    /// HTML attendu de la ligne `n` (à partir de 1) de `text` : version
    /// colorée si le langage est connu, texte échappé sinon.
    fn line_html(path: &str, text: &str, n: usize) -> String {
        highlight::highlight_lines(path, text, usize::MAX)
            .and_then(|v| v.get(n - 1).cloned())
            .unwrap_or_else(|| highlight::escape(text.lines().nth(n - 1).unwrap()))
    }

    fn kinds(f: &DiffFile) -> Vec<&'static str> {
        f.lines.iter().map(|l| l.kind).collect()
    }

    fn consts(n: usize) -> String {
        (1..=n).map(|i| format!("const C{i}: u32 = {i};\n")).collect()
    }

    #[test]
    fn colored_line_bounds() {
        let v = vec!["a".to_string(), "b".to_string()];
        assert_eq!(colored_line(&v, 0), None);
        assert_eq!(colored_line(&v, 1).map(String::as_str), Some("a"));
        assert_eq!(colored_line(&v, 2).map(String::as_str), Some("b"));
        assert_eq!(colored_line(&v, 3), None);
        assert_eq!(colored_line(&[], 1), None);
    }

    #[test]
    fn diff_of_added_deleted_and_modified_files() {
        let t = TestRepo::new("files");
        let old = consts(30);
        // Trois hunks : ligne 3 modifiée, ligne insérée après la 14 (décale la
        // suite), ligne 25 (26 dans la nouvelle version) modifiée.
        let new = old
            .replace("const C3: u32 = 3;\n", "const C3: u32 = 33;\n")
            .replace("const C14: u32 = 14;\n", "const C14: u32 = 14;\nconst INSERTED: u32 = 0;\n")
            .replace("const C25: u32 = 25;\n", "const C25: u32 = 2500;\n");
        let gone = "a\nb\nc\n";
        let base: &[(&str, &[u8])] =
            &[("src/keep.rs", old.as_bytes()), ("src/gone.txt", gone.as_bytes()), ("img.bin", b"\0\x01\x02")];
        let head: &[(&str, &[u8])] =
            &[("src/keep.rs", new.as_bytes()), ("src/new.txt", b"x <y>\ny\n"), ("img.bin", b"\0\x01\x03")];
        let (files, _) = t.collect(base, head, false);
        assert_eq!(files.len(), 4);

        // Fichier modifié : trois en-têtes, numéros et couleurs de la bonne
        // version pour chaque ligne.
        let keep = file(&files, "src/keep.rs");
        assert_eq!((keep.added, keep.deleted, keep.binary), (3, 2, false));
        assert_eq!(kinds(keep).iter().filter(|k| **k == "hdr").count(), 3);
        let mut seen_added = vec![];
        for l in &keep.lines {
            match l.kind {
                "add" | "ctx" => {
                    let n = l.new_no.unwrap() as usize;
                    assert_eq!(l.html, line_html("src/keep.rs", &new, n), "ligne {n}");
                    if l.kind == "add" {
                        seen_added.push(n);
                    }
                }
                _ => assert!(l.new_no.is_none()),
            }
        }
        assert_eq!(seen_added, vec![3, 15, 26]);
        let dels: Vec<&str> = keep.lines.iter().filter(|l| l.kind == "del").map(|l| l.html.as_str()).collect();
        assert_eq!(dels, vec![line_html("src/keep.rs", &old, 3), line_html("src/keep.rs", &old, 25)]);

        // Fichier ajouté : un hunk, toutes les lignes ajoutées, numérotées
        // depuis 1 (pas de version « avant » à colorer).
        let added = file(&files, "src/new.txt");
        assert_eq!((added.added, added.deleted), (2, 0));
        assert_eq!(kinds(added), vec!["hdr", "add", "add"]);
        assert_eq!(added.lines[1].new_no, Some(1));
        assert_eq!(added.lines[1].html, line_html("src/new.txt", "x <y>\ny\n", 1));
        assert!(added.lines[1].html.contains("&lt;y&gt;"));
        assert_eq!(added.lines[2].new_no, Some(2));

        // Fichier supprimé : désigné par son ancien chemin, aucune ligne
        // numérotée dans la nouvelle version.
        let deleted = file(&files, "src/gone.txt");
        assert_eq!((deleted.added, deleted.deleted), (0, 3));
        assert_eq!(kinds(deleted), vec!["hdr", "del", "del", "del"]);
        assert!(deleted.lines.iter().all(|l| l.new_no.is_none()));
        assert_eq!(deleted.lines[1].html, line_html("src/gone.txt", gone, 1));

        let bin = file(&files, "img.bin");
        assert!(bin.binary && bin.lines.is_empty());
    }

    #[test]
    fn diff_of_renamed_files() {
        let t = TestRepo::new("rename");
        let old = consts(20);
        let new = old.replace("const C10: u32 = 10;\n", "const C10: u32 = 1000;\n");
        let base: &[(&str, &[u8])] = &[("src/old_name.rs", old.as_bytes())];
        let head: &[(&str, &[u8])] = &[("src/new_name.rs", new.as_bytes())];

        // Sans détection des renommages (cas de `compute_branch_diff`) :
        // suppression de l'ancien chemin, ajout du nouveau.
        let (files, _) = t.collect(base, head, false);
        let paths: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.added, f.deleted)).collect();
        assert_eq!(paths, vec![("src/new_name.rs", 20, 0), ("src/old_name.rs", 0, 20)]);

        // Avec détection : un seul fichier, au nouveau chemin, réduit à la
        // ligne modifiée ; numéros et couleurs de chaque côté.
        let (files, _) = t.collect(base, head, true);
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!((f.path.as_str(), f.added, f.deleted), ("src/new_name.rs", 1, 1));
        let add = f.lines.iter().find(|l| l.kind == "add").unwrap();
        assert_eq!(add.new_no, Some(10));
        assert_eq!(add.html, line_html("src/new_name.rs", &new, 10));
        let del = f.lines.iter().find(|l| l.kind == "del").unwrap();
        assert_eq!(del.html, line_html("src/old_name.rs", &old, 10));
    }

    #[test]
    fn diff_quality_and_excerpts() {
        let t = TestRepo::new("quality");
        let block = "    let total = items.iter().map(|i| i.price).sum::<u32>();\n    if total > limit { return Err(\"too much\".into()); }\n    let tax = total * rate / 100;\n    log::info!(\"total {} tax {}\", total, tax);\n    let net = total + tax;\n    store.save(net)?;\n    notify(user, net);\n    Ok(net)\n";
        let legacy = format!("fn legacy() -> R {{\n{block}}}\n");
        let key = format!("AKIA{}", "ABCDEFGHIJKLMNOP");
        let new = format!("fn compute() -> R {{\n{block}}}\n\nfn creds() {{\n    let k = \"{key}\";\n}}\n");
        let base: &[(&str, &[u8])] = &[("src/legacy.rs", legacy.as_bytes())];
        let head: &[(&str, &[u8])] = &[("src/legacy.rs", legacy.as_bytes()), ("src/compute.rs", new.as_bytes())];
        let (files, q) = t.collect(base, head, false);
        assert_eq!(files.len(), 1);

        // Complexité : extraits tirés de la nouvelle version, lignes ajoutées
        // repérées.
        let compute = q.functions.iter().find(|f| f.name == "compute").unwrap();
        assert_eq!(compute.code.len(), compute.end - compute.start + 1);
        assert!(compute.code.iter().all(|l| l.added));
        assert_eq!(compute.code[0].no, 1);

        // Doublon trouvé dans le reste du dépôt (corpus de la branche), avec
        // l'extrait de l'autre fichier, non ajouté.
        assert_eq!(q.duplicates.len(), 1);
        let d = &q.duplicates[0];
        assert_eq!(d.here.path, "src/compute.rs");
        assert!(!d.here.code.is_empty());
        assert_eq!(d.others[0].path, "src/legacy.rs");
        assert!(!d.others[0].code.is_empty() && d.others[0].code.iter().all(|l| !l.added));

        // Secret : la ligne marquée de l'extrait est masquée.
        let f = q.findings.iter().find(|f| f.line == 13).expect("secret détecté");
        let marked: Vec<_> = f.code.iter().filter(|l| l.mark).collect();
        assert_eq!(marked.len(), 1);
        assert_eq!(marked[0].no, 13);
        assert!(!marked[0].html.contains(&key), "{}", marked[0].html);
        assert!(f.code.iter().all(|l| !l.html.contains(&key)));
    }

    #[test]
    fn quality_corpus_selection() {
        let t = TestRepo::new("corpus");
        let big = "x".repeat(QUALITY_MAX_FILE + 1);
        let tree = t.tree(&[
            ("src/a.rs", b"fn a() {}\n"),
            ("src/b.rs", b"fn b() {}\n"),
            ("lib/c.rs", b"fn c() {}\n"),
            ("src/zz/d.rs", b"fn d() {}\n"),
            ("node_modules/x/e.rs", b"fn e() {}\n"),
            ("src/target/f.rs", b"fn f() {}\n"),
            ("src/g.py", b"def g(): pass\n"),
            ("README.md", b"# doc\n"),
            ("src/bin.rs", b"\0\x01\x02"),
            ("src/big.rs", big.as_bytes()),
        ]);
        let changed = |path: &str| quality::Changed {
            path: path.into(),
            file_index: 0,
            old_text: None,
            new_text: None,
            added: HashSet::new(),
        };
        let (out, truncated) = quality_corpus(&t.repo, &tree, &[changed("src/a.rs")]);
        let paths: Vec<_> = out.iter().map(|s| s.path.as_str()).collect();
        // Voisins du fichier modifié d'abord, puis ordre alphabétique ; ni le
        // fichier modifié, ni les répertoires ignorés, ni les autres
        // langages, ni les fichiers binaires ou trop gros.
        assert_eq!(paths, vec!["src/b.rs", "lib/c.rs", "src/zz/d.rs"]);
        assert!(!truncated);
        assert_eq!(out[0].text, "fn b() {}\n");

        // Deux langages modifiés : les deux sont cherchés.
        let (out, _) = quality_corpus(&t.repo, &tree, &[changed("src/a.rs"), changed("src/new.py")]);
        assert!(out.iter().any(|s| s.path == "src/g.py"));
        // Aucun langage analysé : corpus vide.
        assert_eq!(quality_corpus(&t.repo, &tree, &[changed("notes.txt")]).0.len(), 0);
    }

    #[test]
    fn excerpts_mask_the_marked_line() {
        let finding = |line: usize, masked: Option<&str>| sast::Finding {
            anchor: String::new(),
            legacy_anchor: String::new(),
            context: String::new(),
            rule: "r",
            severity: "high",
            title: "t",
            cwe: "CWE-798",
            path: "a.txt".into(),
            file_index: 0,
            line,
            snippet: String::new(),
            masked_line: masked.map(str::to_string),
            notes: vec![],
            code: vec![],
        };
        let text: String = (1..=12).map(|i| format!("line{i} <s>\n")).collect();
        let sources = HashMap::from([("a.txt".to_string(), (text, HashSet::from([6])))]);
        let mut q = QualityReport {
            findings: vec![finding(6, Some("k = \"<…[masked]>\"")), finding(2, None), {
                let mut f = finding(1, None);
                f.path = "unknown.txt".into();
                f
            }],
            ..Default::default()
        };
        fill_excerpts(&mut q, &sources, &[]);

        let masked = &q.findings[0];
        let nos: Vec<_> = masked.code.iter().map(|l| l.no).collect();
        assert_eq!(nos, (2..=10).collect::<Vec<_>>());
        for l in &masked.code {
            assert_eq!(l.mark, l.no == 6);
            assert_eq!(l.added, l.no == 6);
            let want = if l.no == 6 { "k = &quot;&lt;…[masked]&gt;&quot;".to_string() } else { format!("line{} &lt;s&gt;", l.no) };
            assert_eq!(l.html, want);
        }

        // Sans ligne masquée, la ligne marquée garde son texte ; le contexte
        // est borné au début du fichier.
        let plain = &q.findings[1];
        assert_eq!(plain.code.first().map(|l| l.no), Some(1));
        assert_eq!(plain.code.iter().find(|l| l.mark).map(|l| l.html.as_str()), Some("line2 &lt;s&gt;"));
        // Fichier inconnu : pas d'extrait.
        assert!(q.findings[2].code.is_empty());
    }

    #[test]
    fn lockfiles_are_generated() {
        assert!(sast::generated_file("Cargo.lock"));
        assert!(sast::generated_file("web/package-lock.json"));
        assert!(sast::generated_file("node_modules/x/index.js"));
        assert!(!sast::generated_file("src/main.rs"));
    }
}
