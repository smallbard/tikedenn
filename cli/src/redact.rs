// sast-ignore-file : les motifs et leurs tests se détecteraient eux-mêmes.
//! Masquage des secrets dans les extraits de journal publiés sur le tableau
//! (fin du journal d'un agent, processus laissés en place) : le tableau est
//! partagé, alors que les journaux contiennent des sorties d'outils brutes
//! (`env`, `cat .env`, `ssh user@hôte`…). Motifs dans l'esprit des règles
//! SAST du site (`site/src/sast.rs`) : jetons d'API, clés privées, JWT,
//! affectations `PASSWORD=` / `KEY=`, identifiants dans une URL, adresses IP,
//! `user@hôte`. Le détail reste disponible localement avec `tkd logs`.

use crate::config::tail;
use regex::{Captures, Regex};
use std::net::{IpAddr, Ipv6Addr};
use std::path::Path;
use std::sync::OnceLock;

const MASK: &str = "[masked]";

struct Patterns {
    token: Regex,
    private_key: Regex,
    url_credentials: Regex,
    bearer: Regex,
    secret_assignment: Regex,
    env_assignment: Regex,
    user_host: Regex,
    ipv4: Regex,
    ipv6: Regex,
    blob: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let re = |p: &str| Regex::new(p).unwrap_or_else(|e| panic!("invalid redaction pattern {p}: {e}"));
        Patterns {
            // Jetons d'API (GitHub, GitLab, Slack, Stripe, Google, OpenAI,
            // Anthropic, npm, AWS), JWT.
            token: re(concat!(
                r"\b(gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}",
                r"|xox[baprs]-[A-Za-z0-9-]{10,}|[sr]k_(live|test)_[A-Za-z0-9]{16,}|AIza[0-9A-Za-z_-]{35}",
                r"|sk-ant-[A-Za-z0-9_-]{16,}|sk-(proj-)?[A-Za-z0-9_-]{24,}|npm_[A-Za-z0-9]{36}|(AKIA|ASIA)[0-9A-Z]{16}",
                r"|eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})"
            )),
            private_key: re(r"-----BEGIN [A-Z ]*PRIVATE KEY( BLOCK)?-----"),
            url_credentials: re(r"\b([a-zA-Z][a-zA-Z0-9+.-]*://)[^/\s:@'\x22]+:[^/\s@'\x22]+@"),
            bearer: re(r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]{12,}"),
            // `DB_PASSWORD=…`, `"api_key": "…"`, `--token=…`, `secret: …`
            secret_assignment: re(concat!(
                r#"(?i)([\w.-]*(password|passwd|pwd|pass|secret|token|api[_-]?key|access[_-]?key|private[_-]?key"#,
                r#"|credentials?|auth|cookie|session|key)\b["']?\s*(=|:=|=>|:)\s*)("[^"]*"|'[^']*'|[^\s,;}'"]+)"#
            )),
            // Sortie de `env` / `.env` : `NOM=valeur` en début de ligne.
            env_assignment: re(r"^(\s*(export\s+)?[A-Za-z_][A-Za-z0-9_]*=).+$"),
            user_host: re(r"\b[A-Za-z0-9._%+-]+@[A-Za-z][A-Za-z0-9-]*(\.[A-Za-z0-9-]+)*\b"),
            ipv4: re(r"\b(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}\b"),
            ipv6: re(r"\b[0-9A-Fa-f]{0,4}(:[0-9A-Fa-f]{0,4}){2,7}\b"),
            // Ligne de base64 isolée (corps de clé, certificat, blob encodé).
            blob: re(r"^\s*[A-Za-z0-9+/]{40,}={0,2}\s*$"),
        }
    })
}

/// Adresses laissées visibles : boucle locale, adresse non spécifiée.
fn harmless_ip(ip: IpAddr) -> bool {
    ip.is_loopback() || ip.is_unspecified()
}

/// Masque les secrets d'une ligne.
fn redact_line(line: &str) -> String {
    let p = patterns();
    if p.blob.is_match(line) && line.chars().any(|c| c.is_ascii_uppercase()) && line.chars().any(|c| c.is_ascii_digit()) {
        return MASK.into();
    }
    let mut out = p.env_assignment.replace(line, |c: &Captures| format!("{}{MASK}", &c[1])).into_owned();
    out = p.token.replace_all(&out, MASK).into_owned();
    out = p.url_credentials.replace_all(&out, |c: &Captures| format!("{}{MASK}@", &c[1])).into_owned();
    out = p.bearer.replace_all(&out, |c: &Captures| format!("{} {MASK}", &c[1])).into_owned();
    out = p
        .secret_assignment
        .replace_all(&out, |c: &Captures| {
            if c[4].contains(MASK) {
                c[0].to_string()
            } else {
                format!("{}{MASK}", &c[1])
            }
        })
        .into_owned();
    out = p.user_host.replace_all(&out, "[user@host]").into_owned();
    out = p
        .ipv4
        .replace_all(&out, |c: &Captures| match c[0].parse::<IpAddr>() {
            Ok(ip) if harmless_ip(ip) => c[0].to_string(),
            _ => "[ip]".to_string(),
        })
        .into_owned();
    p.ipv6
        .replace_all(&out, |c: &Captures| {
            // Un chiffre au moins : `add::bad`, `a::b` (chemins Rust) ne sont pas des adresses.
            match c[0].parse::<Ipv6Addr>() {
                Ok(ip) if !harmless_ip(IpAddr::V6(ip)) && c[0].chars().any(|ch| ch.is_ascii_digit()) => "[ip]".to_string(),
                _ => c[0].to_string(),
            }
        })
        .into_owned()
}

/// Masque les secrets d'un texte (blocs de clé privée compris).
pub fn redact(text: &str) -> String {
    let p = patterns();
    let mut out = Vec::new();
    let mut in_key = false;
    for line in text.lines() {
        if in_key {
            if line.contains("-----END ") {
                in_key = false;
            }
            continue;
        }
        if p.private_key.is_match(line) {
            out.push("[masked private key]".to_string());
            in_key = !line.contains("-----END ");
            continue;
        }
        out.push(redact_line(line));
    }
    out.join("\n")
}

/// Fin d'un journal, secrets masqués, à publier sur le tableau. Le masquage
/// porte sur une fenêtre plus large que l'extrait, pour qu'un bloc de clé
/// commencé avant l'extrait soit reconnu.
pub fn log_excerpt(path: &Path, lines: usize, max_chars: usize) -> String {
    let content = std::fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    let window = tail(&content, lines + 200, usize::MAX);
    tail(&redact(&window), lines, max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Secrets découpés : pas de faux positif des scanners du dépôt distant.
    const GH_TOKEN: &str = concat!("ghp_", "16C7e42F292c6912E7710c838347Ae178B4a");

    #[test]
    fn github_token_is_masked() {
        let out = redact(&format!("git push https://x-access-token:{GH_TOKEN}@github.com/o/r.git\nGH token {GH_TOKEN} ok"));
        assert!(!out.contains(GH_TOKEN), "{out}");
        assert!(!out.contains("16C7e42F"), "{out}");
        assert!(out.contains("https://[masked]@github.com/o/r.git"), "{out}");
        assert!(out.ends_with("GH token [masked] ok"), "{out}");
    }

    #[test]
    fn ip_addresses_are_masked() {
        assert_eq!(redact("ssh: connect to host 203.0.113.42 port 22: refused"), "ssh: connect to host [ip] port 22: refused");
        assert_eq!(redact("listening on 2001:db8::8a2e:370:7334"), "listening on [ip]");
        // Boucle locale, versions, heures et chemins Rust restent lisibles.
        assert_eq!(redact("http://127.0.0.1:8080 and [::1]"), "http://127.0.0.1:8080 and [::1]");
        assert_eq!(redact("at 12:34:56 v1.2.3 std::fs::read add::bad"), "at 12:34:56 v1.2.3 std::fs::read add::bad");
    }

    #[test]
    fn password_lines_are_masked() {
        assert_eq!(redact("PASSWORD=hunter2-s3cret"), "PASSWORD=[masked]");
        assert_eq!(redact("export DB_PASSWORD='p@ss word'"), "export DB_PASSWORD=[masked]");
        assert_eq!(redact(r#"  "api_key": "abcd1234efgh","#), r#"  "api_key": [masked],"#);
        assert_eq!(redact("run --token=abc123def --verbose"), "run --token=[masked] --verbose");
        assert_eq!(redact("secret: s3cr3t"), "secret: [masked]");
        // Sortie de `env` : toutes les valeurs.
        assert_eq!(redact("HOME=/home/someone\nDEPLOY_HOST=vps.internal"), "HOME=[masked]\nDEPLOY_HOST=[masked]");
        assert_eq!(redact("Authorization: Bearer abcdef0123456789xyz"), "Authorization: Bearer [masked]");
    }

    #[test]
    fn user_at_host_is_masked() {
        assert_eq!(redact("ssh deploy@vps.example.net 'systemctl restart'"), "ssh [user@host] 'systemctl restart'");
        assert_eq!(redact("git@github.com:o/r.git"), "[user@host]:o/r.git");
        // Version npm, décorateur : pas un hôte.
        assert_eq!(redact("serde@1.0.2 and @types/node"), "serde@1.0.2 and @types/node");
    }

    #[test]
    fn private_keys_and_blobs_are_masked() {
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nafter";
        assert_eq!(redact(key), "[masked private key]\nafter");
        // Corps de clé dont le début est hors de l'extrait.
        assert_eq!(redact("b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAA"), "[masked]");
        // Un sha git (hex minuscule) reste lisible.
        let sha = "ef444cc0a1b2c3d4e5f60718293a4b5c6d7e8f90";
        assert_eq!(redact(sha), sha);
        let jwt = concat!("eyJhbGciOiJIUzI1NiJ9", ".eyJzdWIiOiIxMjM0NTY3ODkwIn0", ".dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U");
        assert_eq!(redact(&format!("cookie {jwt}")), "cookie [masked]");
    }

    #[test]
    fn ordinary_lines_are_kept() {
        let text = "Compiling tkd v0.1.0\ntest result: ok. 12 passed; 0 failed\nkey points: none";
        assert_eq!(redact(text), text);
    }

    #[test]
    fn excerpt_is_redacted_and_cut() {
        let dir = std::env::temp_dir().join(format!("tkd-redact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log");
        std::fs::write(&path, format!("-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----\nTOKEN={GH_TOKEN}\nhost 198.51.100.7\nPASSWORD=x\ndone")).unwrap();
        let out = log_excerpt(&path, 3, 1000);
        assert_eq!(out, "host [ip]\nPASSWORD=[masked]\ndone");
        let all = log_excerpt(&path, 10, 1000);
        assert!(!all.contains("MIIEow") && !all.contains(GH_TOKEN), "{all}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
