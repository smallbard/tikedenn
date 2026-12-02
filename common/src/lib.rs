//! Éléments partagés entre le serveur (`tikedenn-site`) et le CLI des agents
//! (`tkd`) : états du tableau, priorités, règles de transition des agents,
//! normalisation des URL git et types JSON de l'API `/api/v1`.

pub mod api;

/// États du tableau, dans l'ordre de gauche à droite.
pub const STATUSES: [&str; 6] = ["draft", "todo", "progress", "review", "deploy", "done"];

pub fn is_valid_status(s: &str) -> bool {
    STATUSES.contains(&s)
}

/// Priorités (0 = basse … 3 = urgente) ; les agents prennent d'abord les
/// tâches les plus prioritaires, puis les plus anciennes.
pub const PRIORITIES: [&str; 4] = ["low", "normal", "high", "urgent"];
pub const DEFAULT_PRIORITY: i64 = 1;

pub fn priority_label(p: i64) -> &'static str {
    PRIORITIES.get(p as usize).copied().unwrap_or("normal")
}

/// Agent d'un projet : `""` = agent par défaut du worker, `claude` ou `pi`,
/// `none` = projet réservé aux humains (aucun agent ne prend ses tâches).
pub const PROJECT_AGENTS: [&str; 4] = ["", "claude", "pi", "none"];
pub const NO_AGENT: &str = "none";

pub fn is_valid_project_agent(s: &str) -> bool {
    PROJECT_AGENTS.contains(&s)
}

/// Nom de publication d'un projet (argument de `publish <name>`) : vide (pas de
/// publication) ou 1 à 64 caractères parmi lettres, chiffres, `-`, `_`, `.`,
/// sans `-` initial (il serait pris pour une option de `publish`).
pub fn is_valid_publish_name(s: &str) -> bool {
    s.len() <= 64
        && !s.starts_with('-')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Transitions permises à un agent (un humain peut tout faire depuis l'UI) :
/// prendre une tâche prête, la soumettre en revue ou l'abandonner, et —
/// pour le déploiement — la terminer ou la renvoyer en revue en cas d'échec.
/// `draft → todo` (tâche prête) et `review → deploy` (approbation) restent
/// des décisions humaines.
pub fn agent_may_move(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("todo", "progress")
            | ("progress", "review")
            | ("progress", "todo")
            | ("deploy", "done")
            | ("deploy", "review")
    )
}

/// Forme canonique d'une URL de dépôt git, pour comparer une URL https, ssh
/// ou scp (`git@hote:chemin`) : `hote/chemin` en minuscules, sans `.git`,
/// sans identifiants ni slash final.
pub fn normalize_repo_url(url: &str) -> String {
    let mut s = url.trim().to_ascii_lowercase();
    if let Some(i) = s.find("://") {
        s = s[i + 3..].to_string();
    } else if let Some((user_host, path)) = s.split_once(':') {
        // Forme scp : git@github.com:owner/repo
        s = format!("{user_host}/{path}");
    }
    if let Some(i) = s.find('@') {
        if s[..i].find('/').is_none() {
            s = s[i + 1..].to_string();
        }
    }
    let s = s.trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    // Port éventuel du ssh (hote:22/chemin) retiré pour comparer les hôtes.
    match s.split_once('/') {
        Some((host, path)) => {
            let host = host.split(':').next().unwrap_or(host);
            format!("{host}/{path}")
        }
        None => s.to_string(),
    }
}

/// Nom de branche dérivé d'une tâche : `task/<id>-<titre-en-slug>`.
pub fn task_branch_name(id: i64, title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("task/{id}")
    } else {
        format!("task/{id}-{slug}")
    }
}

/// Vrai si `branch` désigne la branche de base d'un projet dont la branche
/// configurée est `default_branch` (vide = main, sinon master) : une tâche
/// ne doit jamais travailler dessus (le worker la réinitialiserait, y
/// pousserait sans revue ou la supprimerait). Comparaison insensible à la
/// casse (systèmes de fichiers qui l'ignorent) et au préfixe `refs/heads/`.
pub fn is_base_branch(branch: &str, default_branch: &str) -> bool {
    let norm = |b: &str| {
        let b = b.trim();
        b.strip_prefix("refs/heads/").unwrap_or(b).to_ascii_lowercase()
    };
    let branch = norm(branch);
    if branch.is_empty() {
        return false;
    }
    match norm(default_branch).as_str() {
        "" => branch == "main" || branch == "master",
        base => branch == base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_names() {
        for ok in ["", "site", "my-site", "a_b.c", "x-"] {
            assert!(is_valid_publish_name(ok), "{ok}");
        }
        for bad in ["-x", "--list", "--repo", "a b", "a/b", "é", &"a".repeat(65)] {
            assert!(!is_valid_publish_name(bad), "{bad}");
        }
    }

    #[test]
    fn repo_urls_are_normalized() {
        let canon = "github.com/smallbard/tikedenn";
        for url in [
            "https://github.com/smallbard/tikedenn",
            "https://github.com/smallbard/tikedenn.git",
            "https://x-access-token:abc@github.com/Smallbard/Tikedenn/",
            "git@github.com:smallbard/tikedenn.git",
            "ssh://git@github.com:22/smallbard/tikedenn.git",
            "ssh://git@github.com/smallbard/tikedenn",
        ] {
            assert_eq!(normalize_repo_url(url), canon, "{url}");
        }
        assert_ne!(normalize_repo_url("https://gitlab.com/smallbard/tikedenn"), canon);
    }

    #[test]
    fn agent_transitions() {
        assert!(agent_may_move("todo", "progress"));
        assert!(agent_may_move("progress", "review"));
        assert!(agent_may_move("deploy", "done"));
        assert!(!agent_may_move("draft", "todo"));
        assert!(!agent_may_move("review", "deploy"));
        assert!(!agent_may_move("review", "done"));
        assert!(!agent_may_move("todo", "done"));
    }

    #[test]
    fn branch_names() {
        assert_eq!(task_branch_name(42, "Add a /login page!"), "task/42-add-a-login-page");
        assert_eq!(task_branch_name(7, "Édition"), "task/7-dition");
        assert_eq!(task_branch_name(3, "!!!"), "task/3");
        assert!(task_branch_name(1, &"a".repeat(100)).len() <= 48);
    }

    #[test]
    fn base_branches() {
        for b in ["main", "master", " Main ", "refs/heads/main"] {
            assert!(is_base_branch(b, ""), "{b}");
        }
        assert!(!is_base_branch("", ""));
        assert!(!is_base_branch("task/1-main", ""));
        assert!(!is_base_branch("mainline", ""));
        assert!(is_base_branch("develop", "develop"));
        assert!(is_base_branch("Develop", " develop "));
        // Base configurée : main n'est plus la base du projet.
        assert!(!is_base_branch("main", "develop"));
    }
}
