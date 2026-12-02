// sast-ignore-file : les règles et leurs tests se détecteraient eux-mêmes.
//! Analyse statique de sécurité (SAST) des lignes ajoutées par une branche :
//! règles par motifs (secrets en dur, injections SQL / commande, eval, XSS,
//! désérialisation, TLS désactivé, cryptographie faible…), à la manière de
//! semgrep / gitleaks en version minimale. Une ligne dont un commentaire
//! contient `nosec`, `sast-ignore` ou `NOSONAR` est ignorée ; un fichier dont
//! un commentaire contient `sast-ignore-file` aussi (ce fichier-ci : ses
//! règles et tests se détecteraient eux-mêmes). Ces exclusions, comme les
//! fichiers générés et les lignes trop longues, sont comptées et affichées
//! (`Skipped`) : le relecteur voit ce qui n'a pas été analysé.

use crate::highlight::CodeLine;
use crate::quality::{lang_of, Lang};
use crate::review::Note;
use fancy_regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Lignes ajoutées d'un fichier texte : (numéro, contenu).
pub struct AddedLines {
    pub path: String,
    pub file_index: usize,
    pub lines: Vec<(usize, String)>,
    /// Le fichier demande à ne pas être analysé (`sast-ignore-file`).
    pub ignored: bool,
}

/// Le fichier demande-t-il à être exclu de l'analyse (marqueur dans un
/// commentaire) ?
pub fn file_ignored(text: &str) -> bool {
    text.lines().any(|l| comment_has_marker(l, FILE_MARKER))
}

const FILE_MARKER: &str = concat!("sast-ignore", "-file");
/// Marqueurs d'exclusion d'une ligne.
const LINE_MARKERS: &[&str] = &["nosec", "sast-ignore", "NOSONAR"];
/// Au-delà (octets), une ligne n'est pas analysée (JSON minifié… : coût des
/// motifs).
const MAX_LINE_LEN: usize = 1000;

/// Position du début du commentaire de la ligne, s'il y en a un : `//`,
/// `/*`, `<!--`, `{#` hors chaîne, `#` ou `--` en début de mot hors chaîne
/// (sauf `#[`, `#!`, `#include`…), ou ligne commençant par `*` ou `;`.
/// Approximation sans connaissance du langage : une erreur ne fait que
/// refuser un marqueur (la ligne reste analysée).
fn comment_start(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('*') || trimmed.starts_with(';') {
        return Some(line.len() - trimmed.len());
    }
    let b = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 1;
            } else if c == q {
                quote = None;
            }
        } else {
            // Octets : `i` n'est pas toujours une limite de caractère.
            let rest = &b[i..];
            let word_start = i == 0 || b[i - 1].is_ascii_whitespace();
            if matches!(c, b'"' | b'\'' | b'`') {
                quote = Some(c);
            } else if [&b"//"[..], b"/*", b"<!--", b"{#"].iter().any(|p| rest.starts_with(p))
                || (c == b'#'
                    && word_start
                    && ![&b"#["[..], b"#!", b"#include", b"#define", b"#if", b"#else", b"#endif", b"#pragma"]
                        .iter()
                        .any(|p| rest.starts_with(p)))
                || (rest.starts_with(b"--") && word_start && rest.get(2).is_some_and(|ch| ch.is_ascii_whitespace()))
            {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Le commentaire de la ligne contient-il `marker` en tant que mot (pas
/// dans un identifiant : `nosecure`, `is_nosec`) ?
fn comment_has_marker(line: &str, marker: &str) -> bool {
    let Some(start) = comment_start(line) else { return false };
    let comment = &line[start..];
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    comment.match_indices(marker).any(|(i, _)| {
        !comment[..i].ends_with(ident) && !comment[i + marker.len()..].starts_with(ident)
    })
}

/// Raison pour laquelle une ligne ajoutée n'est pas analysée.
fn line_skip_reason(line: &str) -> Option<&'static str> {
    if line.len() > MAX_LINE_LEN {
        Some("line longer than 1000 characters")
    } else if LINE_MARKERS.iter().any(|m| comment_has_marker(line, m)) {
        Some("nosec / sast-ignore / NOSONAR comment")
    } else {
        None
    }
}

/// Fichier ou ligne exclu de l'analyse.
pub struct SkippedItem {
    pub path: String,
    pub file_index: usize,
    /// Ligne (0 pour un fichier entier).
    pub line: usize,
}

/// Exclusions d'une même raison.
pub struct SkipGroup {
    pub reason: &'static str,
    /// Fichiers (`true`) ou lignes.
    pub files: bool,
    pub items: Vec<SkippedItem>,
}

impl SkipGroup {
    /// « 2 files skipped (reason) ».
    pub fn label(&self) -> String {
        let n = self.items.len();
        let what = match (self.files, n) {
            (true, 1) => "file",
            (true, _) => "files",
            (false, 1) => "line",
            (false, _) => "lines",
        };
        format!("{n} {what} skipped ({})", self.reason)
    }
}

/// Tout ce qui n'a pas été analysé, par raison (groupes non vides).
#[derive(Default)]
pub struct Skipped {
    pub groups: Vec<SkipGroup>,
}

pub const REASON_FILE_MARKER: &str = "sast-ignore-file comment";
pub const REASON_GENERATED: &str = "lockfile, minified or vendored";
pub const REASON_TOO_LARGE: &str = "diff too large to analyze";

impl Skipped {
    pub fn add(&mut self, reason: &'static str, files: bool, item: SkippedItem) {
        match self.groups.iter_mut().find(|g| g.reason == reason) {
            Some(g) => g.items.push(item),
            None => self.groups.push(SkipGroup { reason, files, items: vec![item] }),
        }
    }
}

/// Langages auxquels une règle s'applique.
#[derive(Clone, Copy)]
enum Scope {
    /// Tout fichier texte (secrets).
    Any,
    /// Tout fichier de code reconnu, hors lignes de commentaire.
    Code,
    /// Langages listés, hors lignes de commentaire.
    Langs(&'static [Lang]),
    /// Tout fichier, hors commentaires (templates HTML compris).
    Markup,
}

struct RuleDef {
    id: &'static str,
    severity: &'static str,
    title: &'static str,
    cwe: &'static str,
    scope: Scope,
    /// Motif principal.
    pattern: &'static str,
    /// Motif qui doit aussi être présent sur la ligne.
    also: Option<&'static str>,
    /// Motif qui annule la détection.
    unless: Option<&'static str>,
    /// Masquer la valeur trouvée (secret).
    secret: bool,
}

const fn rule(
    id: &'static str,
    severity: &'static str,
    title: &'static str,
    cwe: &'static str,
    scope: Scope,
    pattern: &'static str,
) -> RuleDef {
    RuleDef { id, severity, title, cwe, scope, pattern, also: None, unless: None, secret: false }
}

const PY: &[Lang] = &[Lang::Python];
const JS: &[Lang] = &[Lang::Js];
const RUST: &[Lang] = &[Lang::Rust];
const C: &[Lang] = &[Lang::CLike];
const SCRIPTS: &[Lang] = &[Lang::Js, Lang::Python, Lang::CLike, Lang::Hash];

/// Valeurs factices qui ne sont pas de vrais secrets.
const PLACEHOLDER: &str = r#"(?i)(\$\{|\{\{|<[a-z_-]+>|%\(|example|changeme|change_me|placeholder|dummy|your[_-]|xxxx|\*\*\*\*|redacted|secret_here|env\(|getenv|environ)"#;

fn rules() -> &'static [RuleDef] {
    static R: OnceLock<Vec<RuleDef>> = OnceLock::new();
    R.get_or_init(|| {
        vec![
            // --- Secrets
            RuleDef { secret: true, ..rule("aws-access-key", "high", "AWS access key", "CWE-798", Scope::Any,
                r"\b(AKIA|ASIA)[0-9A-Z]{16}\b") },
            RuleDef { secret: true, ..rule("private-key", "high", "Private key", "CWE-321", Scope::Any,
                r"-----BEGIN ((RSA|EC|DSA|OPENSSH|PGP|ENCRYPTED) )?PRIVATE KEY( BLOCK)?-----") },
            RuleDef { secret: true, ..rule("api-token", "high", "API token (GitHub, Slack, Stripe, Google, OpenAI, Anthropic…)", "CWE-798", Scope::Any,
                r"\b(gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{50,}|xox[baprs]-[A-Za-z0-9-]{10,}|[sr]k_live_[A-Za-z0-9]{20,}|AIza[0-9A-Za-z_-]{35}|sk-ant-[A-Za-z0-9_-]{20,}|sk-(proj-)?[A-Za-z0-9]{32,}|glpat-[A-Za-z0-9_-]{20})") },
            RuleDef { secret: true, ..rule("jwt", "medium", "Hard-coded JSON Web Token", "CWE-798", Scope::Any,
                r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}") },
            RuleDef { secret: true, unless: Some(PLACEHOLDER), ..rule("hardcoded-secret", "high", "Hard-coded password or secret", "CWE-798", Scope::Any,
                r#"(?i)\b[a-z_]*(password|passwd|pwd|secret|api_?key|access_?token|auth_?token|client_?secret|private_?key)\b["']?\s*(:|=|:=|=>)\s*["'](?P<v>[^"'\s]{6,})["']"#) },
            RuleDef { secret: true, unless: Some(r"(?i)(\$\{|\{\{|<[a-z_-]+>|example|user:pass@|:password@|localhost)"), ..rule("url-credentials", "medium", "Credentials in a URL", "CWE-798", Scope::Any,
                r#"\b[a-z][a-z0-9+.-]*://[^/\s:@'"]+:(?P<v>[^/\s:@'"]+)@[^\s'"]+"#) },
            // --- Injections
            RuleDef { also: Some(r#"(format!\s*\(|\bformat\s*\(|\.format\s*\(|String\.format|sprintf|\bf["']|["']\s*\+|\+\s*["']|["']\s*%\s*[\w(]|\$\{|\{\}|#\{)"#), ..rule("sql-injection", "high", "SQL query built from strings (use bound parameters)", "CWE-89", Scope::Code,
                r#"(?i)["'`][^"'`]*\b(select\s[^"'`]*\bfrom|insert\s+into|update\s+\w+\s+set|delete\s+from)\b"#) },
            rule("command-injection", "high", "Shell command execution", "CWE-78", Scope::Code,
                r#"(\bos\.system\s*\(|\bos\.popen\s*\(|subprocess\.\w+\(.*shell\s*=\s*True|Runtime\.getRuntime\(\)\.exec|\bchild_process\b|\bexecSync\s*\(|\bshell_exec\s*\(|\bpassthru\s*\(|\bpopen\s*\(|Command::new\(\s*"(sh|bash|zsh|cmd|cmd\.exe|powershell)"\s*\))"#),
            rule("code-eval", "high", "Dynamic code evaluation", "CWE-95", Scope::Langs(SCRIPTS),
                r#"(?<![\w.])(eval|exec)\s*\((?!\s*\))|new\s+Function\s*\(|set(Timeout|Interval)\s*\(\s*["'`]"#),
            // --- Web
            rule("xss-sink", "medium", "Unescaped HTML (XSS risk)", "CWE-79", Scope::Markup,
                r#"(\.(inner|outer)HTML\s*\+?=(?!=)|insertAdjacentHTML\s*\(|document\.write(ln)?\s*\(|dangerouslySetInnerHTML|\bv-html\b|\|\s*safe\b|\bmark_safe\s*\(|\bMarkup\s*\(|\.html_safe\b)"#),
            rule("cors-wildcard", "medium", "CORS open to any origin", "CWE-942", Scope::Any,
                r#"(?i)(access-control-allow-origin["']?\s*[:,]\s*["']\*|allow_origin\s*\(\s*(Any|"\*")|CorsLayer::(permissive|very_permissive)|\borigin\s*:\s*["']\*["']|allow_origins\s*=\s*\[\s*["']\*)"#),
            // --- Désérialisation, TLS, crypto
            RuleDef { unless: Some(r"(SafeLoader|safe_load|CSafeLoader)"), ..rule("unsafe-deserialization", "high", "Unsafe deserialization", "CWE-502", Scope::Code,
                r#"(\bpickle\.loads?\s*\(|\bcPickle\.loads?\s*\(|\bmarshal\.loads?\s*\(|\byaml\.(unsafe_)?load\s*\(|\bObjectInputStream\b|\bunserialize\s*\(|\bBinaryFormatter\b|\bshelve\.open\s*\()"#) },
            rule("tls-disabled", "high", "TLS certificate verification disabled", "CWE-295", Scope::Any,
                r#"(?i)(\bverify\s*=\s*False|danger_accept_invalid_(certs|hostnames)\s*\(\s*true|InsecureSkipVerify\s*:\s*true|rejectUnauthorized\s*:\s*false|NODE_TLS_REJECT_UNAUTHORIZED\s*=\s*["']?0|CURLOPT_SSL_VERIFY(PEER|HOST)\s*,\s*(0|false)|SSL_VERIFY_NONE|check_hostname\s*=\s*False|curl\s(.*\s)?(-k|--insecure)\b|wget\s.*--no-check-certificate)"#),
            RuleDef { unless: Some(r"(?i)(usedforsecurity\s*=\s*False|checksum|etag|cache|git|fingerprint)"), ..rule("weak-hash", "low", "Weak hash algorithm (MD5 / SHA-1)", "CWE-328", Scope::Code,
                r#"(?i)(\bhashlib\.(md5|sha1)\b|\b(Md5|Sha1)::new\b|\bmd5::compute\b|MessageDigest\.getInstance\(\s*"(MD5|SHA-?1)"|createHash\(\s*["'](md5|sha1)["']|\bMD5\.Create\(|\bSHA1\.Create\()"#) },
            rule("weak-cipher", "medium", "Weak cipher or mode (DES, RC4, ECB)", "CWE-327", Scope::Code,
                r#"(?i)(\b(des|3des|rc4|arc4|blowfish)\b\s*[.(:]|\bDES(ede)?\b.*(cipher|getInstance|new)|/ECB/|\bMODE_ECB\b|\bEcb\b)"#),
            RuleDef { also: Some(r"(?i)(token|secret|password|passwd|nonce|salt|session|otp|key\b|csrf)"), ..rule("weak-random", "medium", "Non-cryptographic random used for a secret", "CWE-338", Scope::Code,
                r#"(\bMath\.random\s*\(|\brandom\.(random|randint|choice|choices|randrange)\s*\(|\brand::random\b|\bnew\s+Random\s*\(|\brand\s*\(\s*\)|\bmt_rand\s*\()"#) },
            // --- Système
            rule("insecure-permissions", "medium", "World-writable permissions", "CWE-732", Scope::Any,
                r#"(\bchmod\s+(-R\s+)?0?777\b|\b0o?777\b|\b0o?666\b)"#),
            rule("insecure-tempfile", "low", "Insecure temporary file", "CWE-377", Scope::Code,
                r#"(\btempfile\.mktemp\s*\(|\bmktemp\s*\(|\btmpnam\s*\(|["']/tmp/[\w.-]+["'])"#),
            rule("unsafe-c-function", "medium", "Unbounded C string function (buffer overflow)", "CWE-120", Scope::Langs(C),
                r#"\b(strcpy|strcat|gets|sprintf|vsprintf|scanf)\s*\("#),
            rule("rust-unsafe", "low", "Unsafe Rust block", "CWE-242", Scope::Langs(RUST),
                r#"\bunsafe\s*(\{|fn\b|impl\b)"#),
            rule("python-assert", "low", "assert used for a check (removed with -O)", "CWE-617", Scope::Langs(PY),
                r#"^\s*assert\s.*\b(auth|admin|permission|is_authenticated|user|role|token)"#),
            RuleDef { unless: Some(r"(?i)https?://(localhost|127\.|0\.0\.0\.0|\[::1\]|[\w.-]*example\.(com|org|net)|schemas\.|www\.w3\.org|json-schema\.org|xmlns)"), ..rule("cleartext-http", "low", "Cleartext HTTP URL", "CWE-319", Scope::Code,
                r#"["'`]http://[^\s"'`]+"#) },
            rule("debug-enabled", "low", "Debug mode enabled", "CWE-489", Scope::Any,
                r#"(?i)(\bDEBUG\s*=\s*True\b|app\.run\(.*debug\s*=\s*True|\bdebug\s*:\s*true\b.*prod)"#),
            rule("js-postmessage-wildcard", "medium", "postMessage to any origin", "CWE-345", Scope::Langs(JS),
                r#"\.postMessage\s*\(.*,\s*["']\*["']"#),
        ]
    })
}

struct Compiled {
    def: &'static RuleDef,
    pattern: Regex,
    also: Option<Regex>,
    unless: Option<Regex>,
}

fn compiled() -> &'static [Compiled] {
    static C: OnceLock<Vec<Compiled>> = OnceLock::new();
    C.get_or_init(|| {
        let re = |p: &str| Regex::new(p).unwrap_or_else(|e| panic!("règle SAST invalide {p}: {e}"));
        rules()
            .iter()
            .map(|def| Compiled { def, pattern: re(def.pattern), also: def.also.map(re), unless: def.unless.map(re) })
            .collect()
    })
}

/// Un problème de sécurité détecté.
pub struct Finding {
    pub anchor: String,
    /// Ancre de l'ancien format, voir `QualityReport::attach_notes`.
    pub legacy_anchor: String,
    pub context: String,
    pub rule: &'static str,
    pub severity: &'static str,
    pub title: &'static str,
    pub cwe: &'static str,
    pub path: String,
    pub file_index: usize,
    pub line: usize,
    /// Ligne concernée (secret masqué).
    pub snippet: String,
    /// Ligne complète aux secrets masqués, si elle en contient.
    pub masked_line: Option<String>,
    pub notes: Vec<Note>,
    /// Lignes autour du constat (rempli par `git_diff`).
    pub code: Vec<CodeLine>,
}

impl Finding {
    pub fn cwe_url(&self) -> String {
        format!("https://cwe.mitre.org/data/definitions/{}.html", self.cwe.trim_start_matches("CWE-"))
    }
}

fn severity_rank(s: &str) -> u8 {
    match s {
        "high" => 0,
        "medium" => 1,
        _ => 2,
    }
}

/// Fichiers jamais analysés (verrous de dépendances, minifiés, dépendances
/// vendorisées) : générés, aussi repliés par défaut dans le diff.
pub fn generated_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.contains(".min.")
        || name.ends_with(".lock")
        || matches!(name, "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" | "go.sum" | "Cargo.lock" | "poetry.lock")
        || path.split('/').any(|d| matches!(d, "node_modules" | "vendor" | "third_party"))
}

fn is_comment(line: &str) -> bool {
    let t = line.trim_start();
    ["//", "#", "/*", "*", "--", "<!--", ";"].iter().any(|p| t.starts_with(p)) && !t.starts_with("#[") && !t.starts_with("#!")
        && !t.starts_with("#include") && !t.starts_with("#define")
}

/// Motifs de valeurs secrètes masquées sans constituer une règle : elles
/// peuvent figurer sur une ligne signalée par une autre règle (`curl -k -u
/// admin:motdepasse`). Le groupe `v`, s'il existe, délimite la valeur.
const REDACT_ONLY: &[&str] = &[
    // curl / wget : -u utilisateur:mot de passe, --password=…
    r#"(?:^|\s)(?:-u|--user|--proxy-user)(?:\s+|=)["']?[^\s:"']+:(?P<v>[^\s"']+)"#,
    r#"(?i)--(?:http-|ftp-)?password(?:\s+|=)["']?(?P<v>[^\s"']+)"#,
    // En-tête d'authentification.
    r#"(?i)\b(?:bearer|basic|token)\s+(?P<v>[A-Za-z0-9._~+/=-]{8,})"#,
    // Affectation (guillemets facultatifs) : PASSWORD=valeur, "token": "valeur".
    r#"(?i)\b[a-z_]*(?:password|passwd|pwd|secret|token|api_?key|private_?key)\b["']?\s*(?::|=|:=|=>)\s*["']?(?P<v>[^\s"'(),;$]{4,})(?![\w.(])"#,
];

/// Motifs de masquage : ceux des règles de secrets puis `REDACT_ONLY`.
fn redactors() -> &'static [Regex] {
    static R: OnceLock<Vec<Regex>> = OnceLock::new();
    R.get_or_init(|| {
        let re = |p: &str| Regex::new(p).unwrap_or_else(|e| panic!("motif de masquage invalide {p}: {e}"));
        rules().iter().filter(|d| d.secret).map(|d| re(d.pattern)).chain(REDACT_ONLY.iter().map(|p| re(p))).collect()
    })
}

/// Masque toutes les valeurs secrètes d'une ligne, quelle que soit la règle
/// qui l'a signalée : la valeur (groupe `v`) ou, à défaut, toute la
/// correspondance. Seuls quelques caractères de tête sont gardés (au plus 4,
/// et un tiers de la valeur).
pub fn redact(line: &str) -> String {
    let mut ranges: Vec<(usize, usize)> = vec![];
    for re in redactors() {
        for caps in re.captures_iter(line).flatten() {
            if let Some(m) = caps.name("v").or_else(|| caps.get(0)) {
                if m.start() < m.end() {
                    ranges.push((m.start(), m.end()));
                }
            }
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = vec![];
    for (s, e) in ranges {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    for (s, e) in merged {
        let value = &line[s..e];
        let keep = (value.chars().count() / 3).min(4);
        out.push_str(&line[pos..s]);
        out.extend(value.chars().take(keep));
        out.push_str("…[masked]");
        pos = e;
    }
    out.push_str(&line[pos..]);
    out
}

/// Trace d'un texte (empreinte stable pour l'ancre, FNV-1a sur 48 bits).
fn short_hash(s: &str) -> String {
    format!("{:012x}", crate::util::fnv64(s.trim().as_bytes()) & 0xffff_ffff_ffff)
}

/// Trace de l'ancien format d'ancre (`DefaultHasher`, non garanti stable
/// entre versions de Rust), pour rattacher les commentaires déjà posés.
fn legacy_short_hash(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.trim().hash(&mut h);
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

/// Nombre maximal de constats affichés.
const MAX_FINDINGS: usize = 100;

/// Analyse les lignes ajoutées ; renvoie les constats (triés par gravité,
/// tronqués), leur nombre total et les exclusions.
pub fn scan(files: &[AddedLines]) -> (Vec<Finding>, usize, Skipped) {
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut skipped = Skipped::default();
    for f in files {
        let file_reason = if f.ignored {
            Some(REASON_FILE_MARKER)
        } else if generated_file(&f.path) {
            Some(REASON_GENERATED)
        } else {
            None
        };
        if let Some(reason) = file_reason {
            skipped.add(reason, true, SkippedItem { path: f.path.clone(), file_index: f.file_index, line: 0 });
            continue;
        }
        let lang = lang_of(&f.path);
        for (n, text) in &f.lines {
            if let Some(reason) = line_skip_reason(text) {
                skipped.add(reason, false, SkippedItem { path: f.path.clone(), file_index: f.file_index, line: *n });
                continue;
            }
            let comment = is_comment(text);
            for c in compiled() {
                let applies = match c.def.scope {
                    Scope::Any => true,
                    Scope::Code => lang.is_some() && !comment,
                    Scope::Langs(ls) => lang.is_some_and(|l| ls.contains(&l)) && !comment,
                    Scope::Markup => !comment,
                };
                if !applies {
                    continue;
                }
                if !c.pattern.is_match(text).unwrap_or(false)
                    || c.also.as_ref().is_some_and(|r| !r.is_match(text).unwrap_or(false))
                    || c.unless.as_ref().is_some_and(|r| r.is_match(text).unwrap_or(false))
                {
                    continue;
                }
                let masked = redact(text);
                let snippet = masked.trim().to_string();
                let masked_line = (masked != *text).then_some(masked);
                let anchor = format!("sast:{}:{}:{}", c.def.id, f.path, short_hash(text));
                if !seen.insert(anchor.clone()) {
                    continue;
                }
                out.push(Finding {
                    context: format!(
                        "Security ({} severity, {}) — {} in {}:{}: `{}`",
                        c.def.severity,
                        c.def.cwe,
                        c.def.title,
                        f.path,
                        n,
                        snippet.chars().take(200).collect::<String>()
                    ),
                    legacy_anchor: format!("sast:{}:{}:{}", c.def.id, f.path, legacy_short_hash(text)),
                    anchor,
                    rule: c.def.id,
                    severity: c.def.severity,
                    title: c.def.title,
                    cwe: c.def.cwe,
                    path: f.path.clone(),
                    file_index: f.file_index,
                    line: *n,
                    snippet,
                    masked_line,
                    notes: vec![],
                    code: vec![],
                });
            }
        }
    }
    out.sort_by(|a, b| {
        (severity_rank(a.severity), &a.path, a.line).cmp(&(severity_rank(b.severity), &b.path, b.line))
    });
    let total = out.len();
    out.truncate(MAX_FINDINGS);
    (out, total, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_hit(path: &str, line: &str) -> Vec<&'static str> {
        let files = [AddedLines { path: path.into(), file_index: 0, lines: vec![(1, line.into())], ignored: false }];
        scan(&files).0.into_iter().map(|f| f.rule).collect()
    }

    /// Ancre stable (valeur figée : FNV-1a, pas `DefaultHasher`), avec le
    /// chemin, et l'ancien format conservé pour rattacher l'existant.
    #[test]
    fn anchors_are_stable() {
        assert_eq!(short_hash("  eval(x)  "), format!("{:012x}", crate::util::fnv64(b"eval(x)") & 0xffff_ffff_ffff));
        assert_eq!(short_hash("eval(x)"), "c1466dc1f2ea");
        let f = &findings("src/a.js", "eval(userInput);")[0];
        assert!(f.anchor.starts_with("sast:") && f.anchor.contains(":src/a.js:"), "{}", f.anchor);
        assert_ne!(f.anchor, f.legacy_anchor);
        assert!(f.legacy_anchor.ends_with(&legacy_short_hash("eval(userInput);")));
    }

    #[test]
    fn all_rules_compile() {
        assert_eq!(compiled().len(), rules().len());
    }

    #[test]
    fn detects_common_issues() {
        let key = format!("AKIA{}", "ABCDEFGHIJKLMNOP");
        assert_eq!(rules_hit("conf/app.env", &format!("AWS_KEY={key}")), vec!["aws-access-key"]);
        assert_eq!(rules_hit("src/db.py", r#"password = "hunter2hunter""#), vec!["hardcoded-secret"]);
        assert!(rules_hit("src/db.py", r#"password = os.getenv("DB_PASSWORD")"#).is_empty());
        assert_eq!(rules_hit("src/db.py", r#"cur.execute(f"SELECT * FROM users WHERE id = {uid}")"#), vec!["sql-injection"]);
        assert_eq!(
            rules_hit("src/db.rs", r#"conn.execute(&format!("DELETE FROM t WHERE id = {id}"), [])"#),
            vec!["sql-injection"]
        );
        assert!(rules_hit("src/db.rs", r#"conn.execute("DELETE FROM t WHERE id = ?1", [id])"#).is_empty());
        assert_eq!(rules_hit("src/run.py", "subprocess.run(cmd, shell=True)"), vec!["command-injection"]);
        assert_eq!(rules_hit("web/app.js", "el.innerHTML = userInput;"), vec!["xss-sink"]);
        assert!(rules_hit("web/app.js", "if (el.innerHTML == x) {}").is_empty());
        assert_eq!(rules_hit("web/app.js", "eval(code)"), vec!["code-eval"]);
        assert!(rules_hit("web/app.js", "re.exec(text)").is_empty());
        assert_eq!(rules_hit("src/load.py", "data = yaml.load(f)"), vec!["unsafe-deserialization"]);
        assert!(rules_hit("src/load.py", "data = yaml.load(f, Loader=yaml.SafeLoader)").is_empty());
        assert_eq!(rules_hit("src/http.py", "requests.get(url, verify=False)"), vec!["tls-disabled"]);
        assert_eq!(rules_hit("src/a.rs", "let p = unsafe { *ptr };"), vec!["rust-unsafe"]);
        // Commentaires et marqueurs d'exclusion.
        assert!(rules_hit("src/a.rs", "// unsafe { } est interdit ici").is_empty());
        assert!(rules_hit("src/run.py", "os.system(cmd)  # nosec").is_empty());
    }

    #[test]
    fn markers_only_in_comments() {
        // Marqueur de ligne dans un commentaire, quel que soit le langage.
        for (path, line) in [
            ("src/run.py", "os.system(cmd)  # nosec"),
            ("src/run.py", "os.system(cmd)  # noqa, nosec: entrée fixe"),
            ("web/a.js", "el.innerHTML = x; // nosec"),
            ("web/a.js", "el.innerHTML = x; /* NOSONAR */"),
            ("db.sql", "select 1 -- sast-ignore"),
            ("t.html", "<div>{{ x|safe }}</div> <!-- nosec -->"),
            ("t.html", "{{ x|safe }}{# nosec : échappé #}"),
            ("web/a.js", "el.innerHTML = 'é'; // nosec — déjà échappé"),
            ("src/run.py", "os.system(café)  # nosec"),
        ] {
            assert!(line_skip_reason(line).is_some(), "{line}");
            assert!(rules_hit(path, line).is_empty(), "{line}");
        }
        // Hors commentaire : dans un identifiant, une chaîne, ou comme
        // partie d'un mot.
        for (path, line) in [
            ("src/run.py", "nosec = 1; os.system(cmd)"),
            ("src/run.py", "os.system(cmd_nosec)"),
            ("src/run.py", r#"os.system("echo nosec")"#),
            ("src/run.py", r#"os.system("echo # nosec")"#),
            ("src/run.py", "os.system(cmd)  # nosecurity review"),
            ("web/a.js", r#"el.innerHTML = "// nosec";"#),
            ("src/a.rs", "let p = unsafe { *ptr }; let s = r#\"nosec\"#;"),
        ] {
            assert!(line_skip_reason(line).is_none(), "{line}");
            assert!(!rules_hit(path, line).is_empty(), "{line}");
        }
        // Le gabarit réel qui s'en sert.
        let tpl = r#"{% if cv_lines.is_empty() %}<p class="empty">x</p>{% else %}<pre class="q-code">{% for c in cv_lines.iter() %}<span class="{% if c.added %}add{% endif %}{% if c.mark %} hit{% endif %}"><i>{{ c.no }}</i>{{ c.html|safe }}</span>{% endfor %}</pre>{% endif %}{# nosec : HTML échappé par highlight.rs #}"#;
        assert!(rules_hit("site/templates/code_view.html", tpl).is_empty());
        // Exclusion de fichier : seulement dans un commentaire.
        let m = FILE_MARKER;
        assert!(file_ignored(&format!("fn a() {{}}\n// {m} : motifs de test\n")));
        assert!(file_ignored(&format!("# {m}\nimport os\n")));
        assert!(!file_ignored(&format!("let s = \"{m}\";\n")));
        assert!(!file_ignored(&format!("let {}_x = 1; // my_{m}s\n", m.replace('-', "_"))));
    }

    #[test]
    fn skipped_are_reported() {
        let file = |path: &str, lines: Vec<&str>, ignored: bool| AddedLines {
            path: path.into(),
            file_index: 0,
            lines: lines.into_iter().enumerate().map(|(i, l)| (i + 1, l.to_string())).collect(),
            ignored,
        };
        let long = format!(r#"{{"a": "{}", "password": "hunter2hunter"}}"#, "x".repeat(1000));
        let files = [
            file("src/a.py", vec!["eval(x)", "os.system(cmd)  # nosec", "y = 1  # nosec"], false),
            file("conf/min.json", vec![&long], false),
            file("src/rules.py", vec!["eval(x)"], true),
            file("web/app.min.js", vec!["eval(x)"], false),
        ];
        let (found, total, skipped) = scan(&files);
        assert_eq!((found.len(), total), (1, 1));
        let labels: Vec<String> = skipped.groups.iter().map(|g| g.label()).collect();
        assert_eq!(
            labels,
            [
                "2 lines skipped (nosec / sast-ignore / NOSONAR comment)",
                "1 line skipped (line longer than 1000 characters)",
                "1 file skipped (sast-ignore-file comment)",
                "1 file skipped (lockfile, minified or vendored)",
            ]
        );
        assert_eq!(skipped.groups[0].items.iter().map(|i| i.line).collect::<Vec<_>>(), [2, 3]);
        assert!(scan(&[file("src/a.py", vec!["eval(x)"], false)]).2.groups.is_empty());
    }

    #[test]
    fn secrets_are_masked() {
        let tok = format!("ghp_{}", "a".repeat(36));
        let files =
            [AddedLines { path: "x.txt".into(), file_index: 0, lines: vec![(3, format!("token: {tok}"))], ignored: false }];
        let (found, _, _) = scan(&files);
        assert_eq!(found.len(), 1);
        assert!(!found[0].snippet.contains(&tok) && !found[0].context.contains(&tok));
        assert!(found[0].snippet.contains("ghp_…[masked]"));
        let files = [AddedLines {
            path: "a.py".into(),
            file_index: 0,
            lines: vec![(1, r#"DB_PASSWORD = "hunter2hunter""#.into())],
            ignored: false,
        }];
        assert_eq!(scan(&files).0[0].snippet, r#"DB_PASSWORD = "hunt…[masked]""#);
    }

    fn findings(path: &str, line: &str) -> Vec<Finding> {
        scan(&[AddedLines { path: path.into(), file_index: 0, lines: vec![(1, line.into())], ignored: false }]).0
    }

    /// Aucun des secrets n'apparaît dans `snippet`, `context` ni `masked_line`.
    fn assert_masked(path: &str, line: &str, secrets: &[&str], rule: &str) -> Vec<Finding> {
        let found = findings(path, line);
        assert!(found.iter().any(|f| f.rule == rule), "{rule} attendu pour {line}");
        for f in &found {
            for s in secrets {
                assert!(!f.snippet.contains(s), "{s} en clair dans {}", f.snippet);
                assert!(!f.context.contains(s), "{s} en clair dans {}", f.context);
                assert!(f.masked_line.as_deref().is_some_and(|m| !m.contains(s)));
            }
        }
        found
    }

    #[test]
    fn quoted_keys_are_masked() {
        let f = assert_masked("conf.json", r#"  "password": "hunter2hunter","#, &["hunter2hunter", "2hunter"], "hardcoded-secret");
        assert_eq!(f[0].snippet, r#""password": "hunt…[masked]","#);
        assert_masked("app.py", r#"cfg = {'api_key': 'Zk9pQ2xLm4Rt7', "db": 1}"#, &["Zk9pQ2xLm4Rt7", "2xLm4Rt7"], "hardcoded-secret");
        assert_masked("conf.yaml", r#""client_secret": 'Sup3rS3cretValue'"#, &["Sup3rS3cretValue", "3cretValue"], "hardcoded-secret");
        assert_masked("conf.yaml", r#"auth_token: "Tk_4815162342abc""#, &["Tk_4815162342abc", "5162342abc"], "hardcoded-secret");
    }

    #[test]
    fn every_secret_on_a_line_is_masked() {
        let aws = format!("AKIA{}", "QWERTYUIOPASDFGH");
        let gh = format!("ghp_{}", "b".repeat(36));
        let line = format!("KEY={aws} SECRET={gh}");
        let f = assert_masked("deploy.env", &line, &[&aws, &gh, "QWERTYUIOP", "bbbbbbbb"], "aws-access-key");
        assert!(f.iter().any(|f| f.rule == "api-token"));
        let line = r#"login(password="hunter2hunter", token="Zk9pQ2xLm4Rt7")"#;
        assert_masked("a.py", line, &["hunter2hunter", "Zk9pQ2xLm4Rt7"], "hardcoded-secret");
    }

    #[test]
    fn secrets_masked_on_lines_flagged_by_other_rules() {
        let f = assert_masked("deploy.sh", "curl -k -u admin:S3cr3tPass https://api.internal/x", &["S3cr3tPass", "cr3t"], "tls-disabled");
        assert!(f[0].snippet.contains("admin:"));
        assert_masked("deploy.sh", "DB_PASSWORD=hunter2hunter curl --insecure https://db.internal", &["hunter2hunter"], "tls-disabled");
        assert_masked("run.py", r#"requests.get(url, headers={"Authorization": "Bearer abcDEF123456789xyz"}, verify=False)"#, &["abcDEF123456789xyz"], "tls-disabled");
        let jwt = format!("eyJ{}.eyJ{}.{}", "a".repeat(12), "b".repeat(12), "c".repeat(12));
        let f = assert_masked("run.py", &format!(r#"requests.get(url, cookies={{"s": "{jwt}"}}, verify=False)"#), &[&jwt, "bbbbbbbbbbbb"], "tls-disabled");
        assert!(f.iter().any(|f| f.rule == "jwt"));
        // Rien à masquer : pas de ligne masquée.
        assert!(findings("run.py", "requests.get(url, verify=False)")[0].masked_line.is_none());
        assert_eq!(redact(r#"password = os.getenv("DB_PASSWORD")"#), r#"password = os.getenv("DB_PASSWORD")"#);
    }
}
