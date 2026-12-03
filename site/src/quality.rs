//! Qualité du code d'un diff (onglets Complexity / Duplicated code de la page de diff) :
//! complexité cyclomatique des fonctions touchées par la branche et
//! duplication du code ajouté (blocs identiques ou très proches ailleurs dans
//! le dépôt). Analyse lexicale indépendante du langage, à la manière de
//! lizard : approximative, mais sans arbre syntaxique ni dépendance.

use crate::highlight::CodeLine;
use crate::review::Note;
use crate::sast::Finding;
use crate::util::Fnv64;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Familles de langages reconnues (commentaires, chaînes, fonctions).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Lang {
    Rust,
    Go,
    Js,
    CLike,
    Python,
    /// Langages à commentaires `#` (shell, Ruby, Perl…) : duplication seulement.
    Hash,
    /// CSS et dérivés : duplication seulement.
    Css,
}

/// Langage d'un fichier d'après son extension ; `None` = non analysé.
pub fn lang_of(path: &str) -> Option<Lang> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.contains(".min.") {
        return None;
    }
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => Lang::Rust,
        "go" => Lang::Go,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang::Js,
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "cs" | "java" | "kt" | "kts" | "scala"
        | "swift" | "php" | "dart" | "m" | "mm" | "groovy" => Lang::CLike,
        "py" | "pyw" => Lang::Python,
        "sh" | "bash" | "zsh" | "rb" | "pl" | "pm" | "r" | "ex" | "exs" => Lang::Hash,
        "css" | "scss" | "less" => Lang::Css,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Analyse lexicale

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Ident,
    Num,
    Str,
    Punct,
}

#[derive(Debug)]
struct Tok<'a> {
    kind: Kind,
    text: &'a str,
    /// Ligne (à partir de 1) et colonne (octets) du début du token.
    line: usize,
    col: usize,
}

struct Lexer<'a> {
    b: &'a [u8],
    i: usize,
    line: usize,
    line_start: usize,
}

impl<'a> Lexer<'a> {
    fn bump(&mut self) {
        if self.b[self.i] == b'\n' {
            self.line += 1;
            self.line_start = self.i + 1;
        }
        self.i += 1;
    }

    fn at(&self, k: usize) -> u8 {
        *self.b.get(self.i + k).unwrap_or(&0)
    }

    fn starts(&self, p: &str) -> bool {
        self.b[self.i..].starts_with(p.as_bytes())
    }

    /// Avance jusqu'après `end` (ou la fin du texte).
    fn skip_until(&mut self, end: &str) {
        while self.i < self.b.len() && !self.starts(end) {
            self.bump();
        }
        self.i = (self.i + end.len()).min(self.b.len());
    }

    /// Chaîne délimitée par `q` (échappements `\`), arrêtée en fin de ligne
    /// si elle n'est pas `multiline`.
    fn quoted(&mut self, q: u8, multiline: bool) {
        self.bump();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if c == b'\\' {
                self.bump();
                if self.i < self.b.len() {
                    self.bump();
                }
                continue;
            }
            if c == b'\n' && !multiline {
                return;
            }
            self.bump();
            if c == q {
                return;
            }
        }
    }
}

/// Longueur en octets du caractère UTF-8 qui commence par `lead`.
fn utf8_width(lead: u8) -> usize {
    match lead {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

fn is_ident_byte(c: u8) -> bool {
    c == b'_' || c == b'$' || c.is_ascii_alphanumeric() || c >= 0x80
}

const OPS: [&str; 10] = ["&&", "||", "=>", "->", "::", "==", "!=", "<=", ">=", "?."];

/// Tokens du texte, sans commentaires ; une chaîne = un token.
fn lex(s: &str, lang: Lang) -> Vec<Tok<'_>> {
    let mut lx = Lexer { b: s.as_bytes(), i: 0, line: 1, line_start: 0 };
    let mut out = vec![];
    while lx.i < lx.b.len() {
        let c = lx.b[lx.i];
        if c.is_ascii_whitespace() {
            lx.bump();
            continue;
        }
        let (start, line, col) = (lx.i, lx.line, lx.i - lx.line_start);
        if lx.skip_comment(lang) {
            continue;
        }
        let kind = if lx.starts("\"\"\"") || (lang == Lang::Python && lx.starts("'''")) {
            let q = &s[lx.i..lx.i + 3];
            lx.i += 3;
            lx.skip_until(q);
            Kind::Str
        } else if c == b'"' {
            lx.quoted(b'"', matches!(lang, Lang::Rust | Lang::Hash));
            Kind::Str
        } else if c == b'`' && matches!(lang, Lang::Js | Lang::Go | Lang::Hash) {
            lx.quoted(b'`', true);
            Kind::Str
        } else if c == b'\'' && lang == Lang::Rust {
            lx.rust_quote()
        } else if c == b'\'' {
            lx.quoted(b'\'', false);
            Kind::Str
        } else if c.is_ascii_digit() {
            lx.number()
        } else if is_ident_byte(c) {
            lx.word(lang)
        } else {
            lx.i += OPS.iter().find(|op| lx.starts(op)).map_or(1, |op| op.len());
            Kind::Punct
        };
        out.push(Tok { kind, text: &s[start..lx.i], line, col });
    }
    out
}

impl Lexer<'_> {
    /// Saute un commentaire s'il commence ici.
    fn skip_comment(&mut self, lang: Lang) -> bool {
        let slash = !matches!(lang, Lang::Python | Lang::Hash);
        let hash = matches!(lang, Lang::Python | Lang::Hash);
        if (slash && self.starts("//")) || (hash && self.b[self.i] == b'#') {
            while self.i < self.b.len() && self.b[self.i] != b'\n' {
                self.i += 1;
            }
            return true;
        }
        if slash && self.starts("/*") {
            self.i += 2;
            self.skip_until("*/");
            return true;
        }
        false
    }

    /// `'` en Rust : caractère ('a', '\n') ou durée de vie ('a, 'static).
    fn rust_quote(&mut self) -> Kind {
        let w = utf8_width(self.at(1));
        if self.at(1) == b'\\' {
            self.quoted(b'\'', false);
            Kind::Str
        } else if self.at(1) != b'\'' && self.at(1 + w) == b'\'' {
            self.i += 2 + w;
            Kind::Str
        } else {
            self.i += 1;
            Kind::Punct
        }
    }

    fn number(&mut self) -> Kind {
        self.i += 1;
        while self.i < self.b.len()
            && (self.b[self.i].is_ascii_alphanumeric()
                || self.b[self.i] == b'_'
                || (self.b[self.i] == b'.' && self.at(1).is_ascii_digit()))
        {
            self.i += 1;
        }
        Kind::Num
    }

    /// Identifiant, ou chaîne brute Rust (r"…", r#"…"#, br"…").
    fn word(&mut self, lang: Lang) -> Kind {
        let start = self.i;
        while self.i < self.b.len() && is_ident_byte(self.b[self.i]) {
            self.i += 1;
        }
        let word = &self.b[start..self.i];
        if lang != Lang::Rust || !(word == b"r" || word == b"br") || !matches!(self.at(0), b'"' | b'#') {
            return Kind::Ident;
        }
        let after = self.i;
        let mut hashes = 0;
        while self.at(0) == b'#' {
            self.i += 1;
            hashes += 1;
        }
        if self.at(0) == b'"' {
            self.i += 1;
            let end = format!("\"{}", "#".repeat(hashes));
            self.skip_until(&end);
            Kind::Str
        } else {
            self.i = after;
            Kind::Ident
        }
    }
}

// ---------------------------------------------------------------------------
// Complexité cyclomatique

/// Une fonction trouvée dans un fichier.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub name: String,
    /// Première et dernière lignes (à partir de 1).
    pub start: usize,
    pub end: usize,
    /// Complexité cyclomatique : 1 + nombre de points de décision.
    pub complexity: u32,
    /// Complexité cognitive (SonarSource) : +1 par rupture du flux linéaire
    /// (if, else, boucles, switch/match, catch, ternaire, suite d'opérateurs
    /// logiques), plus la profondeur d'imbrication pour les structures.
    pub cognitive: u32,
}

/// Mots-clés qui ne peuvent pas nommer une fonction (`if (…) {`…).
const CONTROL: &[&str] = &[
    "if", "else", "for", "foreach", "while", "do", "switch", "try", "catch", "finally", "return", "throw",
    "case", "new", "using", "lock", "fixed", "synchronized", "sizeof", "typeof", "elseif", "when", "with",
    "guard", "match", "await", "yield", "checked", "unchecked", "defer",
];

/// Mots-clés de conteneurs (classes, modules…) : leur bloc n'est pas une fonction.
const CONTAINERS: &[&str] = &[
    "class", "struct", "interface", "enum", "namespace", "record", "trait", "impl", "object", "union",
    "module", "extension", "protocol",
];

/// Variation de complexité apportée par le token `i`.
fn decision(toks: &[Tok], i: usize, lang: Lang) -> i32 {
    let t = &toks[i];
    match (t.kind, lang) {
        (Kind::Ident, Lang::Python) => {
            matches!(t.text, "if" | "elif" | "for" | "while" | "except" | "and" | "or" | "case") as i32
        }
        (Kind::Ident, Lang::Rust) => match t.text {
            "if" | "for" | "while" => 1,
            // Un match à n bras ajoute n − 1 chemins (chaque `=>` compte 1).
            "match" => -1,
            _ => 0,
        },
        (Kind::Ident, _) => {
            matches!(t.text, "if" | "for" | "foreach" | "while" | "case" | "catch" | "guard" | "elseif") as i32
        }
        (Kind::Punct, _) => match t.text {
            "&&" | "||" => 1,
            "=>" if lang == Lang::Rust => 1,
            // Ternaire, mais pas `x?: T`, `a?.b`, `String?`…
            "?" if matches!(lang, Lang::Js | Lang::CLike) => {
                let next = toks.get(i + 1).map_or("", |n| n.text);
                (!matches!(next, ":" | "." | ")" | "," | "?" | "=" | ";" | "]" | ">" | "")) as i32
            }
            _ => 0,
        },
        _ => 0,
    }
}

/// Apport cognitif du token `i` (langages à accolades) : (incrément de
/// base, s'ajoute-t-il la profondeur d'imbrication, ouvre-t-il un bloc
/// imbriqué).
fn cognitive_step(toks: &[Tok], i: usize, lang: Lang) -> (u32, bool, bool) {
    let t = &toks[i];
    let prev = i.checked_sub(1).map_or("", |p| toks[p].text);
    let next = toks.get(i + 1).map_or("", |n| n.text);
    match (t.kind, t.text) {
        (Kind::Ident, "if") if prev == "else" => (1, false, true),
        (Kind::Ident, "else") if next == "if" => (0, false, false),
        (Kind::Ident, "else") => (1, false, true),
        (Kind::Ident, "if" | "for" | "foreach" | "while" | "switch" | "catch" | "do" | "select") => (1, true, true),
        (Kind::Ident, "match" | "loop") if lang == Lang::Rust => (1, true, true),
        (Kind::Punct, "?") if decision(toks, i, lang) > 0 => (1, true, false),
        _ => (0, false, false),
    }
}

/// Identifiant précédant un `=` ou `:` (`const f = …`, `key: function…`).
fn assigned_name(header: &[Tok]) -> Option<String> {
    let p = header.iter().position(|t| t.text == "=" || t.text == ":")?;
    let t = header.get(p.checked_sub(1)?)?;
    (t.kind == Kind::Ident).then(|| t.text.to_string())
}

/// Nom et ligne de la fonction si le bloc `{` précédé de `header` en ouvre une.
fn function_header(header: &[Tok], lang: Lang) -> Option<(String, usize)> {
    let keywords: &[&str] = match lang {
        Lang::Rust => &["fn"],
        Lang::Go => &["func"],
        Lang::Js => &["function"],
        Lang::CLike => &["function", "func", "fun", "def"],
        _ => return None,
    };
    if let Some(p) = header.iter().position(|t| t.kind == Kind::Ident && keywords.contains(&t.text)) {
        return Some(keyword_function(header, p, lang));
    }
    if matches!(lang, Lang::Rust | Lang::Go) {
        return None;
    }
    let first = header.first()?;
    if lang == Lang::Js && header.last().map(|t| t.text) == Some("=>") {
        let name = assigned_name(header).unwrap_or_else(|| "<anonymous>".into());
        return Some((name, first.line));
    }
    if matches!(first.text, "else" | "do" | "try" | "finally" | "return" | "new" | "case" | "throw") {
        return None;
    }
    c_like_function(header)
}

/// Fonction introduite par le mot-clé `header[p]` (`fn`, `func`…).
fn keyword_function(header: &[Tok], p: usize, lang: Lang) -> (String, usize) {
    let mut j = p + 1;
    // Méthode Go : func (r *T) Nom(…).
    if lang == Lang::Go && header.get(j).map(|t| t.text) == Some("(") {
        let mut depth = 0;
        while let Some(t) = header.get(j) {
            match t.text {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            j += 1;
            if depth == 0 {
                break;
            }
        }
    }
    let name = match header.get(j) {
        Some(t) if t.kind == Kind::Ident => t.text.to_string(),
        _ => assigned_name(&header[..p]).unwrap_or_else(|| "<anonymous>".into()),
    };
    (name, header[p].line)
}

/// Méthode / fonction C, Java, C#, TS… : `type nom(args) [modificateurs] {`.
fn c_like_function(header: &[Tok]) -> Option<(String, usize)> {
    let q = header.iter().position(|t| t.text == "(")?;
    let name = header.get(q.checked_sub(1)?)?;
    if name.kind != Kind::Ident || CONTROL.contains(&name.text) {
        return None;
    }
    let before = &header[..q];
    if before.iter().any(|t| t.text == "=" || (t.kind == Kind::Ident && CONTAINERS.contains(&t.text))) {
        return None;
    }
    // La liste d'arguments doit être fermée.
    let mut depth = 0;
    let closed = header[q..].iter().any(|t| {
        match t.text {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    closed.then(|| (name.text.to_string(), name.line))
}

/// Fonctions des langages à accolades (blocs `{ }`).
fn brace_functions(toks: &[Tok], lang: Lang) -> Vec<Function> {
    let mut scan = BraceScan {
        out: vec![],
        score: vec![],
        open: vec![],
        header_start: 0,
        depth: 0,
        pending_nest: false,
        last_logic: "",
    };
    for i in 0..toks.len() {
        if toks[i].kind == Kind::Punct && scan.punct(toks, i, lang) {
            continue;
        }
        scan.count(toks, i, lang);
    }
    let BraceScan { mut out, score, .. } = scan;
    for (f, s) in out.iter_mut().zip(score) {
        f.complexity = s.max(1) as u32;
    }
    let last = toks.last().map_or(0, |t| t.line);
    for f in out.iter_mut().filter(|f| f.end == 0) {
        f.end = last;
    }
    out
}

/// État du parcours de [`brace_functions`].
struct BraceScan<'t> {
    out: Vec<Function>,
    /// Complexité cyclomatique brute de chaque fonction de `out`, accumulée en
    /// signé (un `match` vaut −1 avant ses bras) et ramenée à 1 au minimum à
    /// la fin seulement.
    score: Vec<i32>,
    /// Pile des blocs ouverts : fonction éventuelle, profondeur de
    /// parenthèses à restaurer à la fermeture, bloc imbriqué au sens cognitif
    /// (corps d'un if, d'une boucle…).
    open: Vec<(Option<usize>, i32, bool)>,
    header_start: usize,
    depth: i32,
    /// Le prochain `{` (hors parenthèses) est le corps d'une structure.
    pending_nest: bool,
    /// Dernier opérateur logique de l'expression courante (suites && / ||).
    last_logic: &'t str,
}

impl<'t> BraceScan<'t> {
    /// Ponctuation `toks[i]` : blocs, parenthèses, fin d'instruction. Vrai si
    /// elle ouvre ou ferme un bloc (elle ne compte alors pas en complexité).
    fn punct(&mut self, toks: &[Tok<'t>], i: usize, lang: Lang) -> bool {
        let t = &toks[i];
        match t.text {
            "{" if self.depth > 0 => {
                self.open.push((None, self.depth, false));
                self.depth = 0;
                self.last_logic = "";
                return true;
            }
            "{" => {
                let f = function_header(&toks[self.header_start..i], lang).map(|(name, line)| {
                    self.out.push(Function { name, start: line, end: 0, complexity: 1, cognitive: 0 });
                    self.score.push(1);
                    self.out.len() - 1
                });
                self.open.push((f, self.depth, self.pending_nest && f.is_none()));
                self.pending_nest = false;
                self.last_logic = "";
                self.depth = 0;
                self.header_start = i + 1;
                return true;
            }
            "}" => {
                if let Some((f, d, _)) = self.open.pop() {
                    if let Some(f) = f {
                        self.out[f].end = t.line;
                    }
                    self.depth = d;
                }
                self.last_logic = "";
                self.header_start = i + 1;
                return true;
            }
            ";" if self.depth == 0 => {
                self.header_start = i + 1;
                self.pending_nest = false;
                self.last_logic = "";
            }
            ";" | "," => self.last_logic = "",
            "(" | "[" => self.depth += 1,
            ")" | "]" => self.depth -= 1,
            _ => {}
        }
        false
    }

    /// Apport du token `toks[i]` aux complexités de la fonction englobante.
    fn count(&mut self, toks: &[Tok<'t>], i: usize, lang: Lang) {
        let t = &toks[i];
        // Fonction englobante la plus interne et profondeur d'imbrication
        // (blocs de structures ouverts depuis son début).
        let mut nesting = 0;
        let mut current = None;
        for (f, _, nests) in self.open.iter().rev() {
            if f.is_some() {
                current = *f;
                break;
            }
            nesting += *nests as u32;
        }
        let Some(f) = current else { return };
        self.score[f] += decision(toks, i, lang);
        let (base, nested, opens) = cognitive_step(toks, i, lang);
        self.out[f].cognitive += base + if nested { nesting } else { 0 };
        if opens {
            self.pending_nest = true;
        }
        if matches!(t.text, "&&" | "||") && t.kind == Kind::Punct {
            if self.last_logic != t.text {
                self.out[f].cognitive += 1;
            }
            self.last_logic = t.text;
        }
    }
}

/// Fonctions Python (`def`, corps délimité par l'indentation).
fn python_functions(toks: &[Tok]) -> Vec<Function> {
    let (starts, defs) = python_lines(toks);
    let last = toks.last().map_or(0, |t| t.line);
    let mut out: Vec<Function> = defs
        .iter()
        .map(|&(i, indent, line)| {
            let end = starts
                .iter()
                .find(|s| s.0 > line && s.1 <= indent)
                .map_or(last, |s| toks[s.2 - 1].line);
            let name = toks.get(i + 1).filter(|t| t.kind == Kind::Ident).map_or("<anonymous>", |t| t.text);
            Function { name: name.to_string(), start: line, end, complexity: 1, cognitive: 0 }
        })
        .collect();
    let indents: Vec<usize> = defs.iter().map(|d| d.1).collect();
    // Fonction la plus interne contenant chaque ligne : les fonctions sont
    // triées par début et imbriquées, la plus tardive l'emporte.
    let mut inner: Vec<Option<usize>> = vec![None; last + 1];
    for (k, f) in out.iter().enumerate() {
        for slot in &mut inner[f.start..=f.end] {
            *slot = Some(k);
        }
    }
    let innermost = |line: usize| inner.get(line).copied().flatten();
    // Structures ouvertes (colonne de leur ligne) : profondeur d'imbrication.
    let mut nest_stack: Vec<usize> = vec![];
    for (n, &(line, col, first)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(toks.len(), |s| s.2);
        while nest_stack.last().is_some_and(|&c| c >= col) {
            nest_stack.pop();
        }
        let Some(f) = innermost(line) else { continue };
        let nesting = nest_stack.iter().filter(|&&c| c > indents[f]).count() as u32;
        python_line(toks, first..end, &mut out, f, nesting, &innermost);
        if matches!(toks[first].text, "if" | "elif" | "else" | "for" | "while" | "except" | "match") {
            nest_stack.push(col);
        }
    }
    out
}

/// Début d'une ligne logique Python : (ligne, colonne, index du token).
type LineStart = (usize, usize, usize);
/// `def` Python : (index du token, indentation, ligne).
type Def = (usize, usize, usize);

/// Début de chaque ligne logique hors parenthèses et chaque `def`.
fn python_lines(toks: &[Tok]) -> (Vec<LineStart>, Vec<Def>) {
    let mut starts: Vec<LineStart> = vec![];
    let mut defs: Vec<Def> = vec![];
    let (mut depth, mut last_line) = (0i32, 0usize);
    for (i, t) in toks.iter().enumerate() {
        if t.line != last_line {
            last_line = t.line;
            if depth == 0 {
                starts.push((t.line, t.col, i));
            }
        }
        let line_first = starts.last().is_some_and(|s| s.0 == t.line && (s.2 == i || (s.2 + 1 == i && toks[s.2].text == "async")));
        if t.kind == Kind::Ident && t.text == "def" && line_first {
            defs.push((i, starts.last().map_or(0, |s| s.1), t.line));
        }
        match t.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = (depth - 1).max(0),
            _ => {}
        }
    }
    (starts, defs)
}

/// Complexités apportées par la ligne logique `range` dans la fonction `f`
/// (cognitive) et la fonction la plus interne de chaque token (cyclomatique).
fn python_line(
    toks: &[Tok],
    range: std::ops::Range<usize>,
    out: &mut [Function],
    f: usize,
    nesting: u32,
    innermost: &impl Fn(usize) -> Option<usize>,
) {
    let first = range.start;
    let mut last_logic = "";
    for i in range {
        let t = &toks[i];
        if decision(toks, i, Lang::Python) != 0 {
            if let Some(g) = innermost(t.line) {
                out[g].complexity += 1;
            }
        }
        if t.kind != Kind::Ident {
            continue;
        }
        let cog = &mut out[f].cognitive;
        match t.text {
            "if" | "for" | "while" | "except" | "match" if i == first => *cog += 1 + nesting,
            "elif" | "else" if i == first => *cog += 1,
            // Ternaire, compréhension.
            "if" | "for" => *cog += 1 + nesting,
            "and" | "or" => {
                if last_logic != t.text {
                    *cog += 1;
                }
                last_logic = t.text;
            }
            _ => {}
        }
    }
}

/// Fonctions d'un fichier et leur complexité (vide si le langage n'est pas
/// pris en charge).
pub fn functions(text: &str, lang: Lang) -> Vec<Function> {
    let toks = lex(text, lang);
    match lang {
        Lang::Python => python_functions(&toks),
        Lang::Rust | Lang::Go | Lang::Js | Lang::CLike => brace_functions(&toks, lang),
        Lang::Hash | Lang::Css => vec![],
    }
}

// ---------------------------------------------------------------------------
// Duplication

/// Lignes significatives consécutives formant une fenêtre de comparaison.
const WINDOW: usize = 6;
/// En dessous, un bloc seulement « proche » (identifiants différents) n'est
/// pas signalé : trop de faux positifs.
const MIN_SIMILAR_LINES: usize = 8;
/// Fenêtre présente plus souvent dans le corpus (code généré, tables
/// répétitives) : ignorée. Borne la mémoire de l'index et le coût de
/// l'extension des blocs.
const MAX_OCCURRENCES: usize = 32;

/// Mots-clés conservés tels quels à la normalisation (les autres
/// identifiants deviennent `I`).
const KEYWORDS: &[&str] = &[
    "if", "else", "for", "while", "do", "switch", "case", "break", "continue", "return", "fn", "func", "function",
    "def", "let", "const", "var", "mut", "pub", "struct", "impl", "enum", "trait", "match", "loop", "in", "of", "new",
    "try", "catch", "finally", "throw", "throws", "class", "interface", "extends", "implements", "static", "void",
    "true", "false", "null", "nil", "None", "True", "False", "self", "this", "super", "async", "await", "yield",
    "elif", "except", "raise", "with", "lambda", "and", "or", "not", "is", "where", "type", "public", "private",
    "protected", "Some", "Ok", "Err",
];

/// Lignes qui ne comptent pas (imports, directives, attributs).
const SKIPPED_FIRST: &[&str] = &["use", "import", "from", "package", "include", "require", "extern", "mod", "#", "@"];

/// Ligne significative : numéro, empreinte normalisée et empreinte exacte
/// (stables : l'ancre `dup:` en dérive).
struct SigLine {
    line: usize,
    norm: u64,
    exact: u64,
    /// Empreinte normalisée de l'ancien format d'ancre (`DefaultHasher`),
    /// pour rattacher les commentaires posés avant les ancres stables.
    legacy_norm: u64,
}

/// Empreinte en mémoire (index des fenêtres) : jamais enregistrée.
fn hash_of<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

/// Empreinte stable d'une suite de jetons (séparés par 0xff, absent de l'UTF-8).
fn tokens_hash(toks: &[&str]) -> u64 {
    let mut h = Fnv64::new();
    for t in toks {
        h.write(t.as_bytes()).write(&[0xff]);
    }
    h.finish()
}

fn sig_lines(text: &str, lang: Lang) -> Vec<SigLine> {
    let toks = lex(text, lang);
    let mut out = vec![];
    let mut i = 0;
    while i < toks.len() {
        let line = toks[i].line;
        let mut j = i;
        while j < toks.len() && toks[j].line == line {
            j += 1;
        }
        let ts = &toks[i..j];
        i = j;
        let content = ts.iter().any(|t| match t.kind {
            Kind::Ident => !KEYWORDS.contains(&t.text),
            Kind::Num | Kind::Str => true,
            Kind::Punct => false,
        });
        if ts.len() < 3 || !content || SKIPPED_FIRST.contains(&ts[0].text) {
            continue;
        }
        let norm: Vec<&str> = ts
            .iter()
            .map(|t| match t.kind {
                Kind::Ident if KEYWORDS.contains(&t.text) => t.text,
                Kind::Ident => "I",
                Kind::Num => "N",
                Kind::Str => "S",
                Kind::Punct => t.text,
            })
            .collect();
        let exact: Vec<&str> = ts.iter().map(|t| t.text).collect();
        out.push(SigLine { line, norm: tokens_hash(&norm), exact: tokens_hash(&exact), legacy_norm: hash_of(&norm) });
    }
    out
}

/// Fichier source fourni à l'analyse.
pub struct Source {
    pub path: String,
    pub text: String,
}

/// Fichier modifié par la branche.
pub struct Changed {
    pub path: String,
    /// Index du fichier dans le diff (lien vers l'onglet Diff).
    pub file_index: usize,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    /// Lignes ajoutées (numéros dans la nouvelle version).
    pub added: HashSet<usize>,
}

/// Emplacement d'un bloc dupliqué.
pub struct Loc {
    pub path: String,
    pub start: usize,
    pub end: usize,
    /// Texte identique au bloc de la branche (sinon : seulement très proche).
    pub identical: bool,
    /// Le bloc fait partie des lignes ajoutées par la branche.
    pub in_diff: bool,
    pub file_index: Option<usize>,
    /// Code du bloc (rempli par `git_diff`, qui colore les extraits).
    pub code: Vec<CodeLine>,
}

/// Bloc de code ajouté dupliqué ailleurs.
pub struct DupBlock {
    pub anchor: String,
    /// Ancre de l'ancien format (sans chemin), voir `attach_notes`.
    pub legacy_anchor: String,
    pub context: String,
    /// Lignes significatives du bloc.
    pub lines: usize,
    pub here: Loc,
    pub others: Vec<Loc>,
    pub notes: Vec<Note>,
}

/// Fonction touchée par la branche.
pub struct ComplexityItem {
    pub anchor: String,
    pub context: String,
    pub path: String,
    pub file_index: usize,
    pub name: String,
    pub start: usize,
    pub end: usize,
    pub complexity: u32,
    pub cognitive: u32,
    /// Complexités (cyclomatique, cognitive) avant la branche (None :
    /// fonction nouvelle).
    pub before: Option<(u32, u32)>,
    pub notes: Vec<Note>,
    /// Code de la fonction (rempli par `git_diff`).
    pub code: Vec<CodeLine>,
}

/// Seuils usuels (McCabe / SonarQube) : 1–10 simple, 11–20 modérée,
/// 21–50 complexe, au-delà intestable.
pub fn complexity_level(cc: u32) -> &'static str {
    match cc {
        0..=10 => "low",
        11..=20 => "mid",
        21..=50 => "high",
        _ => "very-high",
    }
}

/// Seuils de complexité cognitive (SonarQube signale au-delà de 15).
pub fn cognitive_level(c: u32) -> &'static str {
    match c {
        0..=15 => "low",
        16..=30 => "mid",
        31..=60 => "high",
        _ => "very-high",
    }
}

/// Variation affichée (« +3 », « −2 », « = », « new »).
fn delta(before: Option<u32>, now: u32) -> String {
    match before {
        None => "new".into(),
        Some(b) if b == now => "=".into(),
        Some(b) if b < now => format!("+{}", now - b),
        Some(b) => format!("−{}", b - now),
    }
}

impl ComplexityItem {
    pub fn level(&self) -> &'static str {
        complexity_level(self.complexity)
    }

    pub fn cognitive_level(&self) -> &'static str {
        cognitive_level(self.cognitive)
    }

    pub fn delta(&self) -> String {
        delta(self.before.map(|b| b.0), self.complexity)
    }

    pub fn cognitive_delta(&self) -> String {
        delta(self.before.map(|b| b.1), self.cognitive)
    }
}

/// Rapport de qualité d'un diff.
#[derive(Default)]
pub struct QualityReport {
    /// Fonctions touchées, de la plus complexe à la moins complexe (tronqué).
    pub functions: Vec<ComplexityItem>,
    pub touched_functions: usize,
    /// Fonctions touchées de complexité cyclomatique > 10 / cognitive > 15.
    pub complex_functions: usize,
    pub max_complexity: u32,
    pub cognitive_functions: usize,
    pub max_cognitive: u32,
    pub duplicates: Vec<DupBlock>,
    pub hidden_duplicates: usize,
    /// Lignes significatives ajoutées (langages analysés) et parmi elles,
    /// celles qui sont dupliquées.
    pub added_lines: usize,
    pub duplicated_lines: usize,
    pub scanned_files: usize,
    pub corpus_truncated: bool,
    /// Constats de l'analyse de sécurité (SAST, `sast.rs`), tronqués, et
    /// leur nombre total.
    pub findings: Vec<Finding>,
    pub findings_total: usize,
    /// Fichiers et lignes non analysés par le SAST, par raison.
    pub sast_skipped: crate::sast::Skipped,
    /// Commentaires de qualité dont l'élément n'apparaît plus.
    pub other_notes: Vec<Note>,
}

impl QualityReport {
    /// Nombre de constats de sécurité de la gravité donnée (affichés).
    pub fn findings_of(&self, severity: &str) -> usize {
        self.findings.iter().filter(|f| f.severity == severity).count()
    }

    pub fn hidden_findings(&self) -> usize {
        self.findings_total - self.findings.len()
    }

    pub fn hidden_functions(&self) -> usize {
        self.touched_functions - self.functions.len()
    }

    pub fn max_level(&self) -> &'static str {
        complexity_level(self.max_complexity)
    }

    pub fn max_cognitive_level(&self) -> &'static str {
        cognitive_level(self.max_cognitive)
    }

    pub fn dup_percent(&self) -> f64 {
        if self.added_lines == 0 {
            0.0
        } else {
            self.duplicated_lines as f64 * 100.0 / self.added_lines as f64
        }
    }

    pub fn dup_rate(&self) -> String {
        format!("{:.1} %", self.dup_percent())
    }

    pub fn dup_level(&self) -> &'static str {
        match self.dup_percent() {
            p if p < 3.0 => "low",
            p if p < 10.0 => "mid",
            p if p < 25.0 => "high",
            _ => "very-high",
        }
    }

    /// Répartit les commentaires de revue sur les éléments affichés ; les
    /// autres vont dans `other_notes`. Les commentaires posés sous l'ancien
    /// format d'ancre (`DefaultHasher`, sans chemin pour `dup:`) sont aussi
    /// rattachés ; renvoie les couples (ancienne ancre, nouvelle) utilisés,
    /// à réécrire en base (`review::migrate_anchors`) tant que l'ancien
    /// calcul donne encore le même résultat.
    pub fn attach_notes(&mut self, mut notes: HashMap<String, Vec<Note>>) -> Vec<(String, String)> {
        let mut migrated = vec![];
        let mut take = |anchor: &str, legacy: Option<&str>| -> Vec<Note> {
            let mut out = notes.remove(anchor).unwrap_or_default();
            if let Some(old) = legacy.filter(|l| !l.is_empty() && *l != anchor) {
                if let Some(old_notes) = notes.remove(old) {
                    out.extend(old_notes);
                    out.sort_by_key(|n| n.id);
                    migrated.push((old.to_string(), anchor.to_string()));
                }
            }
            out
        };
        for f in &mut self.functions {
            f.notes = take(&f.anchor, None);
        }
        for d in &mut self.duplicates {
            d.notes = take(&d.anchor, Some(&d.legacy_anchor));
        }
        for f in &mut self.findings {
            f.notes = take(&f.anchor, Some(&f.legacy_anchor));
        }
        let mut rest: Vec<Note> = notes.into_values().flatten().collect();
        rest.sort_by_key(|n| n.id);
        self.other_notes = rest;
        migrated
    }
}

/// Fonctions touchées affichées au plus.
const MAX_FUNCTIONS: usize = 40;
/// Blocs dupliqués affichés au plus.
const MAX_DUPLICATES: usize = 30;
/// Fonctions touchées par les lignes ajoutées d'un fichier.
fn touched_functions(c: &Changed, lang: Lang) -> Vec<ComplexityItem> {
    let Some(new) = c.new_text.as_deref() else { return vec![] };
    let old = c.old_text.as_deref().map(|t| functions(t, lang)).unwrap_or_default();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = vec![];
    for f in functions(new, lang) {
        // Rang parmi les homonymes du fichier (plusieurs `new`…).
        let k = *seen.entry(f.name.clone()).and_modify(|k| *k += 1).or_insert(0);
        if !(f.start..=f.end).any(|l| c.added.contains(&l)) {
            continue;
        }
        let before = old.iter().filter(|o| o.name == f.name).nth(k).map(|o| (o.complexity, o.cognitive));
        let was = before.map_or(String::new(), |b| format!(" (was {} / {})", b.0, b.1));
        out.push(ComplexityItem {
            anchor: format!("cc:{}:{}{}", c.path, f.name, if k > 0 { format!("#{k}") } else { String::new() }),
            context: format!(
                "Code quality — complexity of `{}` in {}:{}-{}: cyclomatic {}, cognitive {}{was}",
                f.name, c.path, f.start, f.end, f.complexity, f.cognitive
            ),
            path: c.path.clone(),
            file_index: c.file_index,
            name: f.name,
            start: f.start,
            end: f.end,
            complexity: f.complexity,
            cognitive: f.cognitive,
            before,
            notes: vec![],
            code: vec![],
        });
    }
    out
}

/// Fichier du corpus de duplication.
struct CorpusFile<'a> {
    path: &'a str,
    sig: Vec<SigLine>,
    /// Index dans `changed` si le fichier est modifié par la branche.
    changed: Option<usize>,
}

/// Analyse les fichiers modifiés ; `others` = reste du dépôt (même langages)
/// où chercher les doublons.
pub fn analyze(changed: &[Changed], others: &[Source], corpus_truncated: bool) -> QualityReport {
    let mut report = QualityReport { corpus_truncated, ..Default::default() };
    complexity(&mut report, changed);
    duplicates(&mut report, changed, others);
    report
}

/// Complexité des fonctions touchées par la branche, les plus complexes
/// d'abord.
fn complexity(report: &mut QualityReport, changed: &[Changed]) {
    let mut funcs: Vec<ComplexityItem> = changed
        .iter()
        .filter_map(|c| lang_of(&c.path).map(|l| touched_functions(c, l)))
        .flatten()
        .collect();
    funcs.sort_by(|a, b| {
        (b.complexity.max(b.cognitive), b.complexity)
            .cmp(&(a.complexity.max(a.cognitive), a.complexity))
            .then(a.path.cmp(&b.path))
            .then(a.start.cmp(&b.start))
    });
    report.touched_functions = funcs.len();
    report.complex_functions = funcs.iter().filter(|f| f.complexity > 10).count();
    report.max_complexity = funcs.iter().map(|f| f.complexity).max().unwrap_or(0);
    report.cognitive_functions = funcs.iter().filter(|f| f.cognitive > 15).count();
    report.max_cognitive = funcs.iter().map(|f| f.cognitive).max().unwrap_or(0);
    funcs.truncate(MAX_FUNCTIONS);
    report.functions = funcs;
}

/// Duplication : empreintes de fenêtres de lignes normalisées, blocs
/// dupliqués des lignes ajoutées, les plus gros d'abord.
fn duplicates(report: &mut QualityReport, changed: &[Changed], others: &[Source]) {
    let corpus = dup_corpus(changed, others);
    report.scanned_files = corpus.len();
    let windows = window_index(&corpus);
    let mut search = DupSearch {
        corpus: &corpus,
        changed,
        windows: &windows,
        blocks: vec![],
        seen_keys: HashSet::new(),
        dup_lines: HashSet::new(),
    };
    for fi in 0..corpus.len() {
        report.added_lines += search.scan_file(fi);
    }
    report.duplicated_lines = search.dup_lines.len();
    let mut blocks = search.blocks;
    // Blocs de même forme dans un même fichier : ancres distinguées par
    // leur rang (ordre de création : position dans le fichier).
    let mut counts: HashMap<String, usize> = HashMap::new();
    for b in &mut blocks {
        let k = counts.entry(b.anchor.clone()).or_default();
        if *k > 0 {
            b.anchor = format!("{}#{k}", b.anchor);
        }
        *k += 1;
    }
    blocks.sort_by_key(|b| std::cmp::Reverse(b.lines * (b.others.len() + 1)));
    report.hidden_duplicates = blocks.len().saturating_sub(MAX_DUPLICATES);
    blocks.truncate(MAX_DUPLICATES);
    report.duplicates = blocks;
}

/// Corpus de duplication : fichiers modifiés (nouvelle version) puis reste du
/// dépôt, dans un langage connu.
fn dup_corpus<'a>(changed: &'a [Changed], others: &'a [Source]) -> Vec<CorpusFile<'a>> {
    let mut corpus: Vec<CorpusFile> = vec![];
    for (ci, c) in changed.iter().enumerate() {
        if let (Some(lang), Some(text)) = (lang_of(&c.path), c.new_text.as_deref()) {
            corpus.push(CorpusFile { path: &c.path, sig: sig_lines(text, lang), changed: Some(ci) });
        }
    }
    for o in others {
        if let Some(lang) = lang_of(&o.path) {
            corpus.push(CorpusFile { path: &o.path, sig: sig_lines(&o.text, lang), changed: None });
        }
    }
    corpus
}

/// Empreintes des fenêtres de `WINDOW` lignes du corpus.
struct WindowIndex {
    /// Occurrences (fichier, fenêtre) de chaque empreinte ; `None` au-delà de
    /// `MAX_OCCURRENCES`.
    index: HashMap<u64, Option<Vec<(usize, usize)>>>,
    /// Empreinte de chaque fenêtre de chaque fichier (`None` : ignorée).
    hashes: Vec<Vec<Option<u64>>>,
}

fn window_index(corpus: &[CorpusFile]) -> WindowIndex {
    let window_hash = |f: &CorpusFile, s: usize| -> Option<u64> {
        let w = &f.sig[s..s + WINDOW];
        // Fenêtre trop répétitive (champs, lignes identiques) : ignorée.
        let distinct: HashSet<u64> = w.iter().map(|l| l.norm).collect();
        (distinct.len() >= 4).then(|| hash_of(&w.iter().map(|l| l.norm).collect::<Vec<_>>()))
    };
    let mut index: HashMap<u64, Option<Vec<(usize, usize)>>> = HashMap::new();
    let mut hashes: Vec<Vec<Option<u64>>> = vec![];
    for (fi, f) in corpus.iter().enumerate() {
        let hs: Vec<Option<u64>> = (0..f.sig.len().saturating_sub(WINDOW - 1)).map(|s| window_hash(f, s)).collect();
        for (s, h) in hs.iter().enumerate() {
            if let Some(h) = h {
                let entry = index.entry(*h).or_insert_with(|| Some(vec![]));
                if entry.as_ref().is_some_and(|v| v.len() >= MAX_OCCURRENCES) {
                    *entry = None;
                }
                if let Some(v) = entry {
                    v.push((fi, s));
                }
            }
        }
        hashes.push(hs);
    }
    // Empreintes trop fréquentes oubliées : elles ne participent à aucun bloc.
    for hs in hashes.iter_mut() {
        for h in hs.iter_mut() {
            if h.is_some_and(|h| index[&h].is_none()) {
                *h = None;
            }
        }
    }
    WindowIndex { index, hashes }
}

/// Occurrence parallèle d'un bloc en cours d'extension : (fichier, première
/// fenêtre, fenêtre courante).
type Occurrence = (usize, usize, usize);

/// Recherche des blocs dupliqués des fichiers modifiés.
struct DupSearch<'a> {
    corpus: &'a [CorpusFile<'a>],
    changed: &'a [Changed],
    windows: &'a WindowIndex,
    blocks: Vec<DupBlock>,
    /// Ensembles d'occurrences déjà signalés (un bloc vu de chaque côté).
    seen_keys: HashSet<Vec<(usize, usize)>>,
    /// Lignes ajoutées dupliquées (fichier, ligne).
    dup_lines: HashSet<(usize, usize)>,
}

impl DupSearch<'_> {
    /// Cherche les blocs dupliqués du fichier `fi` s'il est modifié ; renvoie
    /// son nombre de lignes significatives ajoutées.
    fn scan_file(&mut self, fi: usize) -> usize {
        let (corpus, windows) = (self.corpus, self.windows);
        let f = &corpus[fi];
        let Some(ci) = f.changed else { return 0 };
        let added = &self.changed[ci].added;
        // Fenêtres majoritairement ajoutées (somme glissante des lignes ajoutées).
        let is_added: Vec<usize> = f.sig.iter().map(|l| added.contains(&l.line) as usize).collect();
        let mut prefix = vec![0usize; is_added.len() + 1];
        for (k, a) in is_added.iter().enumerate() {
            prefix[k + 1] = prefix[k] + a;
        }
        let hs = &windows.hashes[fi];
        // Empreinte de la fenêtre `s` si elle est à comparer.
        let target = |s: usize| hs[s].filter(|_| (prefix[s + WINDOW] - prefix[s]) * 2 >= WINDOW);
        let mut s = 0;
        while s < hs.len() {
            let Some((e, cur)) = target(s).and_then(|h| self.extend(fi, s, h, &target)) else {
                s += 1;
                continue;
            };
            self.record(fi, s, e + WINDOW - s, &cur, added);
            s = e + 1;
        }
        prefix[is_added.len()]
    }

    /// Étend le bloc commençant à la fenêtre `s` (empreinte `h`) du fichier
    /// `fi` tant qu'une occurrence continue en parallèle : dernière fenêtre du
    /// bloc et occurrences (fichier, début, fin). `None` sans occurrence
    /// ailleurs.
    fn extend(
        &self,
        fi: usize,
        s: usize,
        h: u64,
        target: &impl Fn(usize) -> Option<u64>,
    ) -> Option<(usize, Vec<Occurrence>)> {
        let Some(Some(occ)) = self.windows.index.get(&h) else { return None };
        let hashes = &self.windows.hashes;
        // Occurrence (g, t) de la fenêtre `s` ailleurs (pas chevauchante).
        let elsewhere = |s: usize, g: usize, t: usize| g != fi || t.abs_diff(s) >= WINDOW;
        let mut cur: Vec<Occurrence> =
            occ.iter().filter(|&&(g, t)| elsewhere(s, g, t)).map(|&(g, t)| (g, t, t)).collect();
        if cur.is_empty() {
            return None;
        }
        let mut e = s;
        while let Some(h) = (e + 1 < hashes[fi].len()).then(|| target(e + 1)).flatten() {
            let next: Vec<_> = cur
                .iter()
                .filter(|&&(g, _, t)| hashes[g].get(t + 1) == Some(&Some(h)) && elsewhere(e + 1, g, t + 1))
                .map(|&(g, t0, t)| (g, t0, t + 1))
                .collect();
            if next.is_empty() {
                break;
            }
            cur = next;
            e += 1;
        }
        Some((e, cur))
    }

    /// Enregistre le bloc de `len` lignes significatives commençant à `s`
    /// dans le fichier `fi`, s'il a des occurrences identiques ou assez
    /// longues.
    fn record(&mut self, fi: usize, s: usize, len: usize, cur: &[Occurrence], added: &HashSet<usize>) {
        let corpus = self.corpus;
        let exact_of = |g: usize, t: usize| corpus[g].sig[t..t + len].iter().map(|l| l.exact).collect::<Vec<_>>();
        let mine = exact_of(fi, s);
        let mut others: Vec<(usize, usize, bool)> = cur
            .iter()
            .map(|&(g, t0, _)| (g, t0, exact_of(g, t0) == mine))
            .filter(|&(_, _, identical)| identical || len >= MIN_SIMILAR_LINES)
            .collect();
        if others.is_empty() {
            return;
        }
        for l in &corpus[fi].sig[s..s + len] {
            if added.contains(&l.line) {
                self.dup_lines.insert((fi, l.line));
            }
        }
        let mut key: Vec<(usize, usize)> = others.iter().map(|&(g, t, _)| (g, t)).collect();
        key.push((fi, s));
        key.sort_unstable();
        if self.seen_keys.insert(key) {
            others.sort_by_key(|&(g, t, identical)| (!identical, corpus[g].changed.is_none(), g, t));
            self.blocks.push(make_block(corpus, self.changed, fi, s, len, &others));
        }
    }
}

fn make_loc(corpus: &[CorpusFile], changed: &[Changed], g: usize, t: usize, len: usize, identical: bool) -> Loc {
    let f = &corpus[g];
    let (start, end) = (f.sig[t].line, f.sig[t + len - 1].line);
    let c = f.changed.map(|ci| &changed[ci]);
    Loc {
        path: f.path.to_string(),
        start,
        end,
        identical,
        in_diff: c.is_some_and(|c| (start..=end).any(|l| c.added.contains(&l))),
        file_index: c.map(|c| c.file_index),
        code: vec![],
    }
}

fn make_block(
    corpus: &[CorpusFile],
    changed: &[Changed],
    fi: usize,
    s: usize,
    len: usize,
    others: &[(usize, usize, bool)],
) -> DupBlock {
    let here = make_loc(corpus, changed, fi, s, len, true);
    let others: Vec<Loc> = others.iter().take(10).map(|&(g, t, id)| make_loc(corpus, changed, g, t, len, id)).collect();
    let sig = &corpus[fi].sig[s..s + len];
    let mut h = Fnv64::new();
    for l in sig {
        h.write(&l.norm.to_le_bytes());
    }
    let legacy: Vec<u64> = sig.iter().map(|l| l.legacy_norm).collect();
    let mut wheres: Vec<String> = others.iter().take(3).map(|o| format!("{}:{}-{}", o.path, o.start, o.end)).collect();
    if others.len() > 3 {
        wheres.push("…".into());
    }
    let kind = if others.iter().all(|o| o.identical) { "duplicated" } else { "near-duplicate" };
    DupBlock {
        anchor: format!("dup:{}:{:016x}", here.path, h.finish()),
        legacy_anchor: format!("dup:{:016x}", hash_of(&legacy)),
        context: format!(
            "Code quality — {kind} code ({len} lines) in {}:{}-{}, also in {}",
            here.path,
            here.start,
            here.end,
            wheres.join(", ")
        ),
        lines: len,
        here,
        others,
        notes: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cc(text: &str, lang: Lang) -> Vec<(String, u32)> {
        functions(text, lang).into_iter().map(|f| (f.name, f.complexity)).collect()
    }

    fn cognitive(text: &str, lang: Lang) -> Vec<(String, u32)> {
        functions(text, lang).into_iter().map(|f| (f.name, f.cognitive)).collect()
    }

    fn toks(text: &str, lang: Lang) -> Vec<(Kind, &str)> {
        lex(text, lang).into_iter().map(|t| (t.kind, t.text)).collect()
    }

    use Kind::{Ident as I, Num as N, Punct as P, Str as S};

    #[test]
    fn lex_rust_raw_strings() {
        let src = r####"let a = r#"say "hi" // not a comment"#; x"####;
        assert_eq!(
            toks(src, Lang::Rust),
            vec![(I, "let"), (I, "a"), (P, "="), (S, r###"r#"say "hi" // not a comment"#"###), (P, ";"), (I, "x")]
        );
        assert_eq!(toks(r#"r"a\" b"#, Lang::Rust), vec![(S, r#"r"a\""#), (I, "b")]);
        assert_eq!(toks(r#"br"\x" c"#, Lang::Rust), vec![(S, r#"br"\x""#), (I, "c")]);
        // `"#` ne ferme pas une chaîne à deux `#`.
        let two = r####"r##"a "# b"## z"####;
        assert_eq!(toks(two, Lang::Rust), vec![(S, r####"r##"a "# b"##"####), (I, "z")]);
        // Identifiant brut et identifiants `r` / `br` ordinaires.
        assert_eq!(toks("r#type", Lang::Rust), vec![(I, "r"), (P, "#"), (I, "type")]);
        assert_eq!(toks("r + br", Lang::Rust), vec![(I, "r"), (P, "+"), (I, "br")]);
        // Hors Rust, `r"…"` est un identifiant suivi d'une chaîne.
        assert_eq!(toks(r#"r"a""#, Lang::Js), vec![(I, "r"), (S, r#""a""#)]);
        // Chaîne brute sur plusieurs lignes : position du token suivant.
        let t = lex("r#\"a\n\"b\n\"#\n  end", Lang::Rust);
        assert_eq!(t.len(), 2);
        assert_eq!((t[1].text, t[1].line, t[1].col), ("end", 4, 2));
    }

    #[test]
    fn lex_rust_lifetimes_and_chars() {
        assert_eq!(
            toks("fn f<'a>(x: &'a str) -> &'static str", Lang::Rust),
            vec![
                (I, "fn"),
                (I, "f"),
                (P, "<"),
                (P, "'"),
                (I, "a"),
                (P, ">"),
                (P, "("),
                (I, "x"),
                (P, ":"),
                (P, "&"),
                (P, "'"),
                (I, "a"),
                (I, "str"),
                (P, ")"),
                (P, "->"),
                (P, "&"),
                (P, "'"),
                (I, "static"),
                (I, "str"),
            ]
        );
        assert_eq!(toks("'outer: loop", Lang::Rust), vec![(P, "'"), (I, "outer"), (P, ":"), (I, "loop")]);
        // Caractères : simples, échappés, multi-octets, ponctuation.
        assert_eq!(
            toks(r"'a' '\n' '\'' 'é' '{' '\u{1F600}'", Lang::Rust),
            vec![(S, "'a'"), (S, r"'\n'"), (S, r"'\''"), (S, "'é'"), (S, "'{'"), (S, r"'\u{1F600}'")]
        );
        // Un `{` entre apostrophes ne compte pas comme accolade.
        assert_eq!(functions("fn f() { let c = '{'; }\nfn g() {}\n", Lang::Rust).len(), 2);
        // Apostrophes isolées ou en fin de texte : pas de débordement.
        assert_eq!(toks("''", Lang::Rust), vec![(P, "'"), (P, "'")]);
        assert_eq!(toks("'", Lang::Rust), vec![(P, "'")]);
        assert_eq!(toks("'é", Lang::Rust), vec![(P, "'"), (I, "é")]);
    }

    #[test]
    fn lex_triple_quotes() {
        let py = "x = \"\"\"doc \"quoted\" 'q'\n# not a comment\n\"\"\"\ny = '''a\n\"\"\" b'''\nz";
        let t = lex(py, Lang::Python);
        let got: Vec<_> = t.iter().map(|t| (t.kind, t.text, t.line)).collect();
        assert_eq!(
            got,
            vec![
                (I, "x", 1),
                (P, "=", 1),
                (S, "\"\"\"doc \"quoted\" 'q'\n# not a comment\n\"\"\"", 1),
                (I, "y", 4),
                (P, "=", 4),
                (S, "'''a\n\"\"\" b'''", 4),
                (I, "z", 6),
            ]
        );
        // Bloc de texte Java : un seul token, commentaires inclus.
        let java = "String s = \"\"\"\n  // x\n  \"\"\";";
        assert_eq!(
            toks(java, Lang::CLike),
            vec![(I, "String"), (I, "s"), (P, "="), (S, "\"\"\"\n  // x\n  \"\"\""), (P, ";")]
        );
        // `'''` n'est triple qu'en Python.
        assert_eq!(toks("'''", Lang::Js), vec![(S, "''"), (S, "'")]);
        // Chaîne vide suivie d'autre chose.
        assert_eq!(toks("\"\" 1", Lang::Python), vec![(S, "\"\""), (N, "1")]);
    }

    #[test]
    fn lex_unclosed_strings_and_comments() {
        // Chaîne d'une ligne non fermée : arrêtée en fin de ligne.
        let t = lex("a = \"abc\nnext", Lang::Js);
        let got: Vec<_> = t.iter().map(|t| (t.kind, t.text, t.line)).collect();
        assert_eq!(got, vec![(I, "a", 1), (P, "=", 1), (S, "\"abc", 1), (I, "next", 2)]);
        assert_eq!(toks("'abc\nnext", Lang::Python), vec![(S, "'abc"), (I, "next")]);
        // Chaînes multilignes non fermées : jusqu'à la fin du texte.
        assert_eq!(toks("x \"abc\nfn f() {}", Lang::Rust), vec![(I, "x"), (S, "\"abc\nfn f() {}")]);
        assert_eq!(toks("`a\nb", Lang::Js), vec![(S, "`a\nb")]);
        assert_eq!(toks("s = \"\"\"abc\nd", Lang::Python), vec![(I, "s"), (P, "="), (S, "\"\"\"abc\nd")]);
        assert_eq!(toks("r#\"abc\"\nd", Lang::Rust), vec![(S, "r#\"abc\"\nd")]);
        // Antislash final, échappement du guillemet.
        assert_eq!(toks("\"a\\", Lang::Js), vec![(S, "\"a\\")]);
        assert_eq!(toks("\"a\\\"b\" c", Lang::Js), vec![(S, "\"a\\\"b\""), (I, "c")]);
        // Commentaire de bloc non fermé : le reste est ignoré.
        assert_eq!(toks("a /* b\nc", Lang::CLike), vec![(I, "a")]);
        // Une fonction après une chaîne non fermée n'est pas vue en Rust (la
        // chaîne court jusqu'à la fin), mais l'est en JS (arrêt en fin de ligne).
        assert!(functions("const s = \"x\nfn f() { if a {} }\n", Lang::Rust).is_empty());
        assert_eq!(functions("const s = \"x\nfunction f() { if (a) {} }\n", Lang::Js).len(), 1);
    }

    #[test]
    fn cognitive_complexity() {
        // Exemple de la spécification SonarSource : sumOfPrimes = 7.
        let java = "int sumOfPrimes(int max) {\n  int total = 0;\n  OUT: for (int i = 1; i <= max; ++i) {\n    for (int j = 2; j < i; ++j) {\n      if (i % j == 0) {\n        continue OUT;\n      }\n    }\n    total += i;\n  }\n  return total;\n}\n";
        // for +1, for +2 (imbriqué), if +3 ; (continue étiqueté non compté ici) = 6
        assert_eq!(cognitive(java, Lang::CLike), vec![("sumOfPrimes".into(), 6)]);
        let rust = "fn f(a: bool, b: bool, c: bool) {\n    if a && b || c {\n    } else if a {\n        for _ in 0..3 { if b { } }\n    } else {\n    }\n}\n";
        // if 1 + && 1 + || 1 + else if 1 + for 2 + if 3 + else 1 = 10
        assert_eq!(cognitive(rust, Lang::Rust), vec![("f".into(), 10)]);
        let py = "def f(a, b):\n    if a:\n        for x in b:\n            if x and a:\n                pass\n    else:\n        pass\n";
        // if 1 + for 2 + if 3 + and 1 + else 1 = 8
        assert_eq!(cognitive(py, Lang::Python), vec![("f".into(), 8)]);
    }

    #[test]
    fn rust_complexity() {
        let src = r#"
/// if while
fn simple() -> u32 { 1 }

pub fn branchy<'a>(x: &'a str, n: i32) -> Result<(), String> {
    let s = "if && ||";
    let c = '{';
    if n > 0 && x.is_empty() {
        for _ in 0..n {}
    } else if n < 0 || x == "a" {
        while false {}
    }
    match n {
        0 => {}
        1 | 2 => {}
        _ => {}
    }
    let f = |y: i32| { if y > 0 { 1 } else { 2 } };
    Ok(())
}

impl Foo {
    fn method(&self) { if self.a { } }
}
"#;
        // branchy : 1 + if + && + for + if + || + while + 2 (match à 3 bras) + if (closure) = 10
        assert_eq!(cc(src, Lang::Rust), vec![("simple".into(), 1), ("branchy".into(), 10), ("method".into(), 2)]);
        // `match` premier point de décision : le −1 du `match` ne doit pas
        // être absorbé par le plancher à 1 (1 − 1 + 2 bras = 2, pas 3).
        let first = "fn f(x:u8)->u8 { match x { 0 => 1, _ => 2 } }";
        assert_eq!(cc(first, Lang::Rust), vec![("f".into(), 2)]);
    }

    #[test]
    fn js_and_clike_functions() {
        let js = "function a(x) { return x ? 1 : 2; }\nconst b = (y) => { if (y) { } };\nclass C { m(z) { for (;;) { } } }\n";
        assert_eq!(cc(js, Lang::Js), vec![("a".into(), 2), ("b".into(), 2), ("m".into(), 2)]);
        let java = "public class A {\n  public int f(int x) throws E {\n    if (x > 0) { return 1; }\n    switch (x) { case 1: case 2: return 2; }\n    return 0;\n  }\n}\n";
        assert_eq!(cc(java, Lang::CLike), vec![("f".into(), 4)]);
        let go = "func (s *S) Run(a int) error {\n\tif a > 0 && a < 3 {\n\t}\n\treturn nil\n}\n";
        assert_eq!(cc(go, Lang::Go), vec![("Run".into(), 3)]);
    }

    #[test]
    fn python_complexity() {
        let py = "def f(a,\n      b):\n    if a and b:\n        pass\n    def g():\n        for x in a:\n            pass\n    return [x for x in b if x]\n\ndef h():\n    '''if or'''\n    return 1\n";
        let fs = functions(py, Lang::Python);
        let got: Vec<(&str, u32, usize, usize)> =
            fs.iter().map(|f| (f.name.as_str(), f.complexity, f.start, f.end)).collect();
        assert_eq!(got, vec![("f", 5, 1, 8), ("g", 2, 5, 7), ("h", 1, 10, 12)]);
    }

    fn changed(path: &str, text: &str, added: std::ops::RangeInclusive<usize>) -> Changed {
        Changed {
            path: path.into(),
            file_index: 0,
            old_text: None,
            new_text: Some(text.into()),
            added: added.collect(),
        }
    }

    const BLOCK: &str = "    let total = items.iter().map(|i| i.price).sum::<u32>();\n    if total > limit { return Err(\"too much\".into()); }\n    let tax = total * rate / 100;\n    log::info!(\"total {} tax {}\", total, tax);\n    let net = total + tax;\n    store.save(net)?;\n    notify(user, net);\n    Ok(net)\n";

    #[test]
    fn duplication_found_in_repo() {
        let new = format!("fn compute() -> R {{\n{BLOCK}}}\n");
        let renamed = BLOCK.replace("total", "sum").replace("net", "amount");
        let other = format!("fn a() {{}}\n\nfn legacy() -> R {{\n{renamed}}}\n");
        let c = changed("src/new.rs", &new, 1..=10);
        let r = analyze(&[c], &[Source { path: "src/old.rs".into(), text: other }], false);
        assert_eq!(r.duplicates.len(), 1);
        let d = &r.duplicates[0];
        assert_eq!((d.here.start, d.here.end), (1, 9));
        assert_eq!(d.others.len(), 1);
        assert_eq!((d.others[0].path.as_str(), d.others[0].start), ("src/old.rs", 3));
        assert!(!d.others[0].identical);
        assert!(r.duplicated_lines >= 8 && r.added_lines >= r.duplicated_lines);
    }

    #[test]
    fn no_duplication_for_unique_code() {
        let c = changed("src/a.rs", &format!("fn compute() {{\n{BLOCK}}}\n"), 1..=10);
        let r = analyze(&[c], &[Source { path: "src/b.rs".into(), text: "fn x() { 1 }\n".into() }], false);
        assert!(r.duplicates.is_empty());
        assert_eq!(r.duplicated_lines, 0);
        assert_eq!(r.touched_functions, 1);
    }

    /// Fichier généré répétitif (~512 Ko) : chaque fenêtre y apparaît des
    /// milliers de fois ; l'analyse doit rester rapide et sans signalement.
    #[test]
    fn repetitive_generated_file_is_bounded() {
        const PERIOD: &str = "    table.insert(key, 1);\n    if value > limit { flush(); }\n    let x = a.b(c)?;\n    out.push((k, \"v\"));\n    for i in 0..n { s += i; }\n    log::debug!(\"{}\", x);\n";
        let mut text = String::from("fn generated() {\n");
        while text.len() < 512 * 1024 {
            text.push_str(PERIOD);
        }
        text.push_str("}\n");
        let lines = text.lines().count();
        let start = std::time::Instant::now();
        let c = changed("src/gen.rs", &text, 1..=lines);
        let other = Source { path: "src/gen_old.rs".into(), text: text.replacen("fn generated() {", "pub fn old(n: u32) -> u32 {", 1) };
        let r = analyze(&[c], &[other], false);
        let elapsed = start.elapsed();
        assert!(r.duplicates.is_empty(), "{} blocs", r.duplicates.len());
        assert!(elapsed < std::time::Duration::from_secs(5), "analyse trop lente : {elapsed:?}");
    }

    /// Sous le seuil d'occurrences, un bloc répété reste signalé.
    #[test]
    fn duplication_below_occurrence_threshold() {
        let new = format!("fn compute() -> R {{\n{BLOCK}}}\n");
        let others: Vec<Source> = (0..MAX_OCCURRENCES - 1)
            .map(|k| Source { path: format!("src/old{k}.rs"), text: new.clone() })
            .collect();
        let r = analyze(&[changed("src/new.rs", &new, 1..=10)], &others, false);
        assert_eq!(r.duplicates.len(), 1);
        assert_eq!(r.duplicates[0].others.len(), 10); // affichage tronqué
        let others: Vec<Source> = (0..MAX_OCCURRENCES)
            .map(|k| Source { path: format!("src/old{k}.rs"), text: new.clone() })
            .collect();
        let r = analyze(&[changed("src/new.rs", &new, 1..=10)], &others, false);
        assert!(r.duplicates.is_empty());
    }

    fn note(id: i64) -> Note {
        Note { id, author: "a".into(), agent: None, body: format!("n{id}"), created_at: String::new() }
    }

    /// Bloc court (< `MIN_SIMILAR_LINES`) : seules ses copies exactes sont
    /// retenues, si bien que deux variantes renommées (même forme) forment
    /// deux blocs distincts.
    fn short_block() -> (String, String) {
        let x: String = BLOCK.lines().take(WINDOW).map(|l| format!("{l}\n")).collect();
        let y = x.replace("total", "sum").replace("net", "amount");
        (x, y)
    }

    /// Ancre `dup:` stable (valeur figée) et propre à chaque fichier : deux
    /// blocs de même forme dans deux fichiers gardent chacun leurs notes.
    #[test]
    fn dup_anchors_are_stable_and_per_file() {
        let (x, y) = short_block();
        let r = analyze(
            &[changed("src/a.rs", &x, 1..=WINDOW), changed("src/b.rs", &y, 1..=WINDOW)],
            &[Source { path: "src/old1.rs".into(), text: x.clone() }, Source { path: "src/old2.rs".into(), text: y.clone() }],
            false,
        );
        let mut anchors: Vec<&str> = r.duplicates.iter().map(|d| d.anchor.as_str()).collect();
        anchors.sort();
        assert_eq!(anchors, vec!["dup:src/a.rs:965347946fd6196c", "dup:src/b.rs:965347946fd6196c"]);
        // L'ancien format était partagé par les deux blocs.
        assert_eq!(r.duplicates[0].legacy_anchor, r.duplicates[1].legacy_anchor);

        let mut r = r;
        let notes = HashMap::from([
            ("dup:src/a.rs:965347946fd6196c".to_string(), vec![note(1)]),
            ("dup:src/b.rs:965347946fd6196c".to_string(), vec![note(2)]),
        ]);
        assert!(r.attach_notes(notes).is_empty());
        for d in &r.duplicates {
            let want = if d.here.path == "src/a.rs" { 1 } else { 2 };
            assert_eq!(d.notes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![want]);
        }
        assert!(r.other_notes.is_empty());
    }

    /// Deux blocs de même forme dans un même fichier : ancres distinctes.
    #[test]
    fn dup_anchors_distinct_within_a_file() {
        let (x, y) = short_block();
        let new = format!("{x}separator(1, 2, 3);\n{y}");
        let n = new.lines().count();
        let r = analyze(
            &[changed("src/a.rs", &new, 1..=n)],
            &[Source { path: "src/old1.rs".into(), text: x.clone() }, Source { path: "src/old2.rs".into(), text: y.clone() }],
            false,
        );
        let mut anchors: Vec<&str> = r.duplicates.iter().map(|d| d.anchor.as_str()).collect();
        anchors.sort();
        assert_eq!(anchors, vec!["dup:src/a.rs:965347946fd6196c", "dup:src/a.rs:965347946fd6196c#1"]);
    }

    /// Commentaires posés avec l'ancien format : rattachés et à migrer.
    #[test]
    fn legacy_anchor_notes_are_attached() {
        let new = format!("fn compute() -> R {{\n{BLOCK}}}\n");
        let mut r = analyze(&[changed("src/a.rs", &new, 1..=10)], &[Source { path: "src/old.rs".into(), text: new.clone() }], false);
        let (anchor, legacy) = (r.duplicates[0].anchor.clone(), r.duplicates[0].legacy_anchor.clone());
        assert_ne!(anchor, legacy);
        let notes = HashMap::from([(legacy.clone(), vec![note(1)]), (anchor.clone(), vec![note(3)]), ("x".to_string(), vec![note(2)])]);
        let migrated = r.attach_notes(notes);
        assert_eq!(migrated, vec![(legacy, anchor)]);
        assert_eq!(r.duplicates[0].notes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(r.other_notes.iter().map(|n| n.id).collect::<Vec<_>>(), vec![2]);
    }

    /// Beaucoup de fonctions Python : linéaire, et chacune garde sa complexité.
    #[test]
    fn many_python_functions() {
        let py: String = (0..20_000).map(|k| format!("def f{k}(a):\n    if a:\n        return {k}\n    return 0\n")).collect();
        let start = std::time::Instant::now();
        let fs = functions(&py, Lang::Python);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(fs.len(), 20_000);
        assert!(fs.iter().all(|f| f.complexity == 2 && f.end == f.start + 3));
    }
}
