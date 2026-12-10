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

/// Nature d'une tâche (spec-driven) : la consigne du worker en dépend.
/// - `implement` : coder (défaut) ;
/// - `specify` : écrire ou réviser `spec.md` d'une spec du dépôt (le quoi et
///   le pourquoi) ;
/// - `plan` : écrire `plan.md` (le comment) à partir de la spec et du code ;
/// - `breakdown` : découper une spec approuvée en tâches `implement` (créées
///   en draft) ; ne produit pas de commit, son approbation la termine.
pub const TASK_KINDS: [&str; 4] = ["implement", "specify", "plan", "breakdown"];
pub const DEFAULT_KIND: &str = "implement";

pub fn is_valid_task_kind(s: &str) -> bool {
    TASK_KINDS.contains(&s)
}

/// Les tâches de ce type ne modifient que des documents de spec : leur
/// déploiement merge la branche sans lancer `publish`.
pub fn kind_is_docs_only(kind: &str) -> bool {
    matches!(kind, "specify" | "plan")
}

/// Dossier des specs d'un projet dans son dépôt (`""` = `specs`).
pub const DEFAULT_SPEC_DIR: &str = "specs";

pub fn spec_dir_or_default(dir: &str) -> &str {
    let d = dir.trim().trim_matches('/');
    if d.is_empty() {
        DEFAULT_SPEC_DIR
    } else {
        d
    }
}

/// Chemin relatif dans le dépôt (dossier d'une spec `specs/001-export-csv`,
/// dossier des specs d'un projet) : vide, ou 1 à 200 caractères en segments
/// non vides de lettres, chiffres, `-`, `_`, `.`, séparés par `/`, sans
/// `.`/`..` ni `/` initial ou final. Il entre dans le prompt des agents et
/// dans les chemins lus dans le dépôt.
pub fn is_valid_repo_path(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= 200
            && s.split('/').all(|seg| {
                !seg.is_empty()
                    && seg != "."
                    && seg != ".."
                    && !seg.starts_with('-')
                    && seg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            }))
}

/// Identifiants d'exigences cités dans un texte, au format GitHub Spec Kit :
/// `FR-001` (exigence fonctionnelle), `NFR-001`, `SC-001` (critère de
/// succès), `REQ-1`, et user stories `US1` / `US-1`. Dans l'ordre de première
/// apparition, sans doublon, normalisés en majuscules (`US-1` → `US1`).
pub fn requirement_ids(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let bytes = text.as_bytes();
    // Lettres et chiffres ASCII seulement : tranches d'octets (i peut tomber
    // au milieu d'un caractère multi-octets, `text[i..]` paniquerait).
    let ascii = |a: usize, b: usize| String::from_utf8_lossy(&bytes[a..b]).into_owned();
    let mut i = 0;
    while i < bytes.len() {
        // Début de mot seulement (pas de « XFR-001 »).
        if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
            i += 1;
            continue;
        }
        let letters_end = (i..bytes.len()).find(|&j| !bytes[j].is_ascii_alphabetic()).unwrap_or(bytes.len());
        let prefix = ascii(i, letters_end).to_ascii_uppercase();
        let mut j = letters_end;
        let dash = j < bytes.len() && bytes[j] == b'-';
        let known = match prefix.as_str() {
            "FR" | "NFR" | "SC" | "REQ" => dash,
            "US" => true,
            _ => false,
        };
        if !known {
            i = letters_end.max(i + 1);
            continue;
        }
        if dash {
            j += 1;
        }
        let digits_end = (j..bytes.len()).find(|&k| !bytes[k].is_ascii_digit()).unwrap_or(bytes.len());
        let word_ends = digits_end == bytes.len() || !(bytes[digits_end].is_ascii_alphanumeric() || bytes[digits_end] == b'_');
        if digits_end > j && digits_end - j <= 6 && word_ends {
            let id = if prefix == "US" {
                format!("US{}", ascii(j, digits_end).parse::<u32>().unwrap_or(0))
            } else {
                format!("{prefix}-{}", ascii(j, digits_end))
            };
            if !out.contains(&id) {
                out.push(id);
            }
        }
        i = digits_end.max(i + 1);
    }
    out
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
    fn task_kinds_and_repo_paths() {
        for k in TASK_KINDS {
            assert!(is_valid_task_kind(k));
        }
        assert!(!is_valid_task_kind("deploy"));
        assert!(kind_is_docs_only("plan") && !kind_is_docs_only("implement") && !kind_is_docs_only("breakdown"));
        for ok in ["", "specs", "specs/001-export-csv", "docs/specs/a_b.c"] {
            assert!(is_valid_repo_path(ok), "{ok}");
        }
        for bad in ["/specs", "specs/", "a//b", "../x", "a/./b", "a b", "-x", "a/-b", "é", &"a".repeat(201)] {
            assert!(!is_valid_repo_path(bad), "{bad}");
        }
        assert_eq!(spec_dir_or_default(""), "specs");
        assert_eq!(spec_dir_or_default(" /docs/specs/ "), "docs/specs");
    }

    #[test]
    fn requirement_ids_follow_spec_kit() {
        let text = "Covers **FR-001**, fr-002 and SC-010 (see FR-001 again).\n- [US1] story, US-2, NFR-3; REQ-7.\n\
                    Not: XFR-001, FR-, FR-1234567, USB, US1a, FR001, MYUS1.";
        assert_eq!(requirement_ids(text), ["FR-001", "FR-002", "SC-010", "US1", "US2", "NFR-3", "REQ-7"]);
        assert!(requirement_ids("").is_empty());
        // Texte non ASCII (spec rédigée en chinois, accents) : pas de panique.
        assert_eq!(requirement_ids("提示词 FR-001：版本 é US3 ü"), ["FR-001", "US3"]);
        assert_eq!(requirement_ids("US01 and US1"), ["US1"]);
    }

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
