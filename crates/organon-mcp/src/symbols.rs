//! Symbol definitions: where `name` is defined, and its body.
//!
//! The owner's live runs answered "where is X" with `search_files` followed
//! by whole-file reads. A definition lookup returns `file:line` and the
//! definition itself (a function, class, struct, ...) in one call.
//!
//! Definitions are found by reading lines, not by parsing: a line whose
//! first word after modifiers (`pub`, `async`, `export`, ...) is a
//! definition keyword (`fn`, `def`, `class`, `struct`, ...) followed by the
//! name. Bodies end where the braces balance (Rust, JS/TS, Go, Java, C-like)
//! or where the indentation returns (Python).

use std::path::Path;

/// Lines of a body returned at most; longer bodies say where to read on.
pub const MAX_BODY_LINES: usize = 120;
/// Characters of a body returned at most.
pub const MAX_BODY_CHARS: usize = 6_000;
/// Files larger than this are not read.
const MAX_FILE_BYTES: u64 = 512 * 1024;

/// Words that may come before the definition keyword.
const MODIFIERS: &[&str] = &[
    "pub",
    "pub(crate)",
    "pub(super)",
    "pub(self)",
    "async",
    "unsafe",
    "extern",
    "export",
    "default",
    "abstract",
    "final",
    "public",
    "private",
    "protected",
    "override",
    "declare",
    "inline",
    "virtual",
];

/// Definition keywords and the kind they name.
const KEYWORDS: &[(&str, &str)] = &[
    ("fn", "function"),
    ("def", "function"),
    ("function", "function"),
    ("func", "function"),
    ("fun", "function"),
    ("class", "class"),
    ("struct", "struct"),
    ("enum", "enum"),
    ("union", "union"),
    ("trait", "trait"),
    ("interface", "interface"),
    ("type", "type"),
    ("mod", "module"),
    ("macro_rules!", "macro"),
    ("const", "constant"),
    ("static", "constant"),
    ("let", "variable"),
    ("var", "variable"),
];

/// One definition of the symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// function | class | struct | enum | union | trait | interface | type
    /// | module | macro | constant | variable
    pub kind: &'static str,
    /// Line of the definition keyword, 1-based.
    pub line: usize,
    /// First line of `body`: doc comments, attributes and decorators
    /// directly above `line` are included.
    pub start_line: usize,
    /// Last line of `body`.
    pub end_line: usize,
    /// Last line of the whole definition (past `end_line` when cut).
    pub block_end_line: usize,
    /// The definition: leading doc comments/attributes, the signature and
    /// the body, up to [`MAX_BODY_LINES`] / [`MAX_BODY_CHARS`].
    pub body: String,
    /// Where the body continues when it was cut.
    pub next_start_line: Option<usize>,
    /// Inside a Rust `#[cfg(test)]` item (a test module).
    pub in_test: bool,
}

/// Extensions whose definitions this module can read.
const CODE_EXTENSIONS: &[&str] = &[
    "rs", "py", "pyi", "js", "jsx", "mjs", "cjs", "ts", "tsx", "go", "java", "kt", "kts", "scala",
    "c", "h", "cc", "cpp", "hpp", "cs", "swift", "php",
];

/// Whether `path` is source code in a language [`find_definitions`] reads.
pub fn is_code_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| CODE_EXTENSIONS.contains(&e))
}

/// The kind of definition `line` starts for `name`, if any.
pub fn definition_kind(line: &str, name: &str) -> Option<&'static str> {
    let mut rest = line.trim_start();
    // Modifiers, also with arguments: `pub(crate)`, `extern "C"`.
    loop {
        let word = rest.split_whitespace().next()?;
        if MODIFIERS.contains(&word) {
            rest = rest[word.len()..].trim_start();
            if let Some(after) = rest.strip_prefix('"') {
                // extern "C" fn
                rest = after.split_once('"').map_or(after, |(_, r)| r).trim_start();
            }
            continue;
        }
        break;
    }
    // `const fn`, `async fn` after `const`: let the last keyword win.
    let (keyword, kind) = KEYWORDS.iter().copied().find(|(k, _)| {
        rest.strip_prefix(k)
            .is_some_and(|after| after.starts_with(char::is_whitespace))
    })?;
    let mut after = rest[keyword.len()..].trim_start();
    if keyword == "const" || keyword == "static" {
        // `const fn name`, `static mut NAME`
        if let Some(kind) = definition_kind(after, name) {
            return Some(kind);
        }
    }
    // `static mut NAME`, `let mut name`
    after = after.strip_prefix("mut ").unwrap_or(after).trim_start();
    if keyword == "func" {
        // Go methods: `func (r *T) Name(`
        if let Some(receiver) = after.strip_prefix('(') {
            after = receiver.split_once(')').map_or("", |(_, r)| r).trim_start();
        }
    }
    let ident: String = after
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    (ident == name).then_some(kind)
}

/// Definitions of `name` in `text` (the file at `path`, whose extension
/// picks how bodies end).
pub fn find_definitions(path: &Path, text: &str, name: &str) -> Vec<Definition> {
    if name.is_empty() || !text.contains(name) {
        return Vec::new();
    }
    let extension = path.extension().and_then(|e| e.to_str());
    let indent_based = matches!(extension, Some("py" | "pyi"));
    let rust = extension == Some("rs");
    let lines: Vec<&str> = text.lines().collect();
    // Rust test modules: `#[cfg(test)]` at the top level, to the end of
    // the item it marks.
    let test_regions: Vec<(usize, usize)> = if rust {
        lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with("#[cfg(test)]"))
            .map(|(p, _)| (p, brace_block_end(&lines, p, true, "module")))
            .collect()
    } else {
        Vec::new()
    };
    let mut found = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !line.contains(name) {
            continue;
        }
        let Some(kind) = definition_kind(line, name) else {
            continue;
        };
        let start = leading_comments_start(&lines, i, indent_based);
        let end = if indent_based {
            indent_block_end(&lines, i)
        } else {
            brace_block_end(&lines, i, rust, kind)
        };
        let mut definition = render(&lines, kind, i, start, end);
        definition.in_test = test_regions.iter().any(|&(a, b)| a < i && i <= b);
        found.push(definition);
    }
    found
}

/// Definitions of `name` in the file at `path`; empty for unreadable,
/// binary or very large files.
pub fn file_definitions(path: &Path, name: &str) -> Vec<Definition> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if meta.len() > MAX_FILE_BYTES {
        return Vec::new();
    }
    match std::fs::read(path) {
        Ok(bytes) if !bytes.contains(&0) => match std::str::from_utf8(&bytes) {
            Ok(text) => find_definitions(path, text, name),
            Err(_) => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Leading lines attached to a definition at most (doc comments,
/// attributes, decorators).
const MAX_LEADING_LINES: usize = 20;

/// First line of the doc comments, attributes and decorators directly above
/// line `i`.
fn leading_comments_start(lines: &[&str], i: usize, indent_based: bool) -> usize {
    let mut start = i;
    while start > 0 && i - start < MAX_LEADING_LINES {
        let above = lines[start - 1].trim_start();
        let attached = if indent_based {
            above.starts_with('@') || above.starts_with('#')
        } else {
            above.starts_with("///")
                || above.starts_with("//!")
                || above.starts_with("#[")
                || above.starts_with("/**")
                || above == "*"
                || above.starts_with("* ")
                || above.starts_with("*/")
                || above.starts_with('@')
        };
        if !attached {
            break;
        }
        start -= 1;
    }
    start
}

/// Last line of a Python block starting at line `i`: the lines after it
/// that are blank or indented deeper.
fn indent_block_end(lines: &[&str], i: usize) -> usize {
    let indent = indentation(lines[i]);
    let mut end = i;
    // A signature split over lines ends at the line ending with ':' (before
    // any comment).
    let code = |line: &str| line.split('#').next().unwrap_or("").trim_end().to_string();
    while end + 1 < lines.len() && !code(lines[end]).ends_with(':') && end < i + 20 {
        end += 1;
    }
    for (j, line) in lines.iter().enumerate().skip(end + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if indentation(line) <= indent {
            break;
        }
        end = j;
    }
    end
}

fn indentation(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// Lexer state of [`brace_block_end`], carried across lines.
#[derive(Default)]
struct BraceScan {
    /// `{` minus `}` so far.
    braces: i64,
    /// `(` and `[` minus `)` and `]`: a `;` inside (`[u8; 4]`) ends nothing.
    nesting: i64,
    /// A `{` was seen.
    opened: bool,
    /// Inside a string that started with this quote.
    quote: Option<char>,
    /// Inside a `/* */` comment.
    block_comment: bool,
}

impl BraceScan {
    /// Count one line; returns whether a `;` at the top level ended the
    /// declaration before any `{`.
    fn line(&mut self, line: &str, rust: bool) -> bool {
        let chars: Vec<char> = line.chars().collect();
        let mut k = 0;
        while k < chars.len() {
            let c = chars[k];
            let next = chars.get(k + 1).copied();
            if self.block_comment {
                if c == '*' && next == Some('/') {
                    self.block_comment = false;
                    k += 1;
                }
            } else if let Some(q) = self.quote {
                if c == '\\' {
                    k += 1;
                } else if c == q {
                    self.quote = None;
                }
            } else {
                match c {
                    '/' if next == Some('/') => break,
                    '/' if next == Some('*') => {
                        self.block_comment = true;
                        k += 1;
                    }
                    '"' | '`' => self.quote = Some(c),
                    '\'' if !rust => self.quote = Some(c),
                    // Rust: a char literal ('{', '\'', '\u{7b}'), else a lifetime.
                    '\'' if next == Some('\\') => {
                        if let Some(close) = chars.iter().skip(k + 3).position(|&x| x == '\'') {
                            k += close + 3;
                        }
                    }
                    '\'' if chars.get(k + 2) == Some(&'\'') => k += 2,
                    '(' | '[' => self.nesting += 1,
                    ')' | ']' => self.nesting -= 1,
                    '{' => {
                        self.braces += 1;
                        self.opened = true;
                    }
                    '}' => self.braces -= 1,
                    ';' if !self.opened && self.braces == 0 && self.nesting <= 0 => return true,
                    _ => {}
                }
            }
            k += 1;
        }
        // Single-quoted strings do not span lines outside Rust.
        if self.quote == Some('\'') {
            self.quote = None;
        }
        false
    }
}

/// Whether a line ends a statement that has no `;` (Go, JavaScript): it
/// does not end with an operator or an open bracket that continues it.
fn ends_without_semicolon(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or("").trim_end();
    !code.is_empty() && !code.ends_with(|c: char| "=,([{+-*/|&.:<>?!".contains(c))
}

/// Last line of a brace block starting at line `i`: where the braces opened
/// on or after it balance, or the line ending the declaration with `;`
/// before any brace (`struct X;`, `type A = B;`). A constant, variable or
/// type whose first line ends complete, without `;`, is that one line.
fn brace_block_end(lines: &[&str], i: usize, rust: bool, kind: &str) -> usize {
    let mut scan = BraceScan::default();
    for (j, line) in lines.iter().enumerate().skip(i) {
        if scan.line(line, rust) {
            return j;
        }
        if scan.opened && scan.braces <= 0 {
            return j;
        }
        if !scan.opened {
            let statement = matches!(kind, "constant" | "variable" | "type");
            let open = scan.nesting > 0 || scan.quote.is_some() || scan.block_comment;
            if j == i && statement && !open && ends_without_semicolon(line) {
                return i;
            }
            if j > i + 20 {
                // No body found near the signature: a one-line definition.
                return i;
            }
        }
    }
    lines.len().saturating_sub(1).max(i)
}

/// The definition with its body cut to the caps.
fn render(lines: &[&str], kind: &'static str, line: usize, start: usize, end: usize) -> Definition {
    let mut body = String::new();
    let mut last = start;
    let mut next_start_line = None;
    for (j, text) in lines.iter().enumerate().take(end + 1).skip(start) {
        let too_long = body.chars().count() + text.chars().count() + 1 > MAX_BODY_CHARS;
        if j > line && (j - start >= MAX_BODY_LINES || too_long) {
            next_start_line = Some(j + 1);
            break;
        }
        body.push_str(text);
        body.push('\n');
        last = j;
    }
    Definition {
        kind,
        line: line + 1,
        start_line: start + 1,
        end_line: last + 1,
        block_end_line: end + 1,
        body,
        next_start_line,
        in_test: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(file: &str, text: &str, name: &str) -> Vec<Definition> {
        find_definitions(Path::new(file), text, name)
    }

    #[test]
    fn definition_kind_reads_modifiers_and_keywords() {
        let cases = [
            (
                "pub(crate) fn impact_risk_level(total: usize) -> &str {",
                "function",
            ),
            ("    pub async fn impact_risk_level() {", "function"),
            ("pub const fn impact_risk_level() {}", "function"),
            ("pub struct impact_risk_level;", "struct"),
            ("static mut impact_risk_level: u8 = 0;", "constant"),
            ("    let impact_risk_level = 3;", "variable"),
            ("async def impact_risk_level(x):", "function"),
            ("class impact_risk_level(Base):", "class"),
            ("export default function impact_risk_level() {", "function"),
            ("func (s *Server) impact_risk_level() error {", "function"),
            ("extern \"C\" fn impact_risk_level() {}", "function"),
        ];
        for (line, kind) in cases {
            assert_eq!(
                definition_kind(line, "impact_risk_level"),
                Some(kind),
                "{line}"
            );
        }
        for line in [
            "    risk: impact_risk_level(n),",
            "use crate::graph_cmds::impact_risk_level;",
            "fn impact_risk_level_thresholds() {",
            "// fn impact_risk_level is defined below",
        ] {
            assert_eq!(definition_kind(line, "impact_risk_level"), None, "{line}");
        }
    }

    #[test]
    fn rust_body_ends_where_braces_balance_with_doc_comments_above() {
        let text = "use x;\n\n/// Risk from the count.\n#[inline]\npub fn risk(n: usize) -> &'static str {\n    let s = \"}\"; // }\n    if n > 3 { \"high\" } else { \"low\" }\n}\n\nfn other() {}\n";
        let found = defs("a.rs", text, "risk");
        assert_eq!(found.len(), 1);
        let d = &found[0];
        assert_eq!((d.kind, d.line, d.end_line), ("function", 5, 8));
        assert_eq!((d.start_line, d.block_end_line), (3, 8));
        assert!(d.body.starts_with("/// Risk from the count.\n#[inline]\n"));
        assert!(d.body.ends_with("}\n") && !d.body.contains("other"));
        assert_eq!(d.next_start_line, None);
    }

    #[test]
    fn definitions_in_a_rust_test_module_are_marked() {
        let text = "fn helper() {}\n\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n}\n";
        let found: Vec<_> = defs("a.rs", text, "helper")
            .iter()
            .map(|d| d.in_test)
            .collect();
        assert_eq!(found, [false, true]);
        assert!(is_code_file(Path::new("x/a.tsx")) && !is_code_file(Path::new("README.md")));
    }

    #[test]
    fn brace_counting_skips_chars_strings_comments_and_brackets() {
        let end = |file: &str, text: &str, name: &str| defs(file, text, name)[0].end_line;
        // `{` and `"` as char literals; a lifetime is not one.
        let chars = "fn is_open(c: char) -> bool {\n    c == '{'\n}\nfn next() {}\n";
        assert_eq!(end("a.rs", chars, "is_open"), 3);
        let quote = "fn q(c: char) -> bool { c == '\"' || c == '\\'' }\nfn next() {}\n";
        assert_eq!(end("a.rs", quote, "q"), 1);
        let lifetime = "fn f<'a>(x: &'a str) -> &'a str {\n    x\n}\nfn g() {}\n";
        assert_eq!(end("a.rs", lifetime, "f"), 3);
        // `;` inside a type, a block comment and a multi-line string.
        let array = "fn checksum(buf: [u8; 4]) -> u8 {\n    buf[0]\n}\n";
        assert_eq!(end("a.rs", array, "checksum"), 3);
        let comment = "fn c() {\n    /* { */\n    let s = \"a\n{\";\n}\nfn d() {}\n";
        assert_eq!(end("a.rs", comment, "c"), 5);
        // JavaScript single-quoted strings.
        let js = "function f() {\n  return '{';\n}\nfunction g() {}\n";
        assert_eq!(end("a.js", js, "f"), 3);
    }

    #[test]
    fn statements_without_a_semicolon_are_one_line() {
        let go = "var timeout = 5\n\nfunc run() {\n\treturn\n}\n";
        assert_eq!(defs("a.go", go, "timeout")[0].end_line, 1);
        let js = "const LIMIT = {\n  a: 1,\n}\nfunction f() {}\n";
        assert_eq!(defs("a.js", js, "LIMIT")[0].end_line, 3);
    }

    #[test]
    fn python_signatures_with_trailing_comments() {
        let text = "def search(q):  # noqa\n    return q\n\nclass B:\n    pass\n";
        assert_eq!(defs("a.py", text, "search")[0].end_line, 2);
    }

    #[test]
    fn only_the_test_module_is_test_code_and_leading_lines_are_capped() {
        let text = "#[cfg(test)]\nmod tests {\n    fn search() {}\n}\n\npub fn search() {}\n";
        let found: Vec<_> = defs("a.rs", text, "search")
            .iter()
            .map(|d| d.in_test)
            .collect();
        assert_eq!(found, [true, false]);
        let docs = format!("{}fn f() {{}}\n", "/// doc\n".repeat(130));
        let d = &defs("a.rs", &docs, "f")[0];
        assert_eq!(d.line - d.start_line, MAX_LEADING_LINES);
        let star = "    *count += 1;\nlet count = 0;\n";
        assert_eq!(defs("a.rs", star, "count")[0].start_line, 2);
        assert_eq!(
            definition_kind("let mut count = 0;", "count"),
            Some("variable")
        );
    }

    #[test]
    fn declarations_without_a_body_end_at_the_semicolon() {
        let text = "pub struct Unit;\npub type Alias =\n    Vec<u8>;\nfn next() {}\n";
        assert_eq!(defs("a.rs", text, "Unit")[0].end_line, 1);
        assert_eq!(defs("a.rs", text, "Alias")[0].end_line, 3);
    }

    #[test]
    fn python_body_ends_where_the_indentation_returns() {
        let text = "@cache\ndef search_fresh(\n    query,\n):\n    if query:\n\n        return 1\n    return 0\n\ndef other():\n    pass\n";
        let d = &defs("a.py", text, "search_fresh")[0];
        assert_eq!((d.line, d.end_line), (2, 8));
        assert!(d.body.starts_with("@cache\n") && d.body.ends_with("    return 0\n"));
        let class = "class Store:\n    def get(self):\n        return 1\n\nx = 1\n";
        assert_eq!(defs("s.py", class, "Store")[0].end_line, 3);
        assert_eq!(defs("s.py", class, "get")[0].end_line, 3);
    }

    #[test]
    fn long_bodies_are_cut_and_say_where_to_read_on() {
        let mut text = String::from("fn big() {\n");
        for i in 0..300 {
            text.push_str(&format!("    let v{i} = {i};\n"));
        }
        text.push_str("}\n");
        let d = &defs("a.rs", &text, "big")[0];
        assert_eq!(d.end_line, MAX_BODY_LINES);
        assert_eq!(d.block_end_line, 302);
        assert_eq!(d.next_start_line, Some(MAX_BODY_LINES + 1));
        assert_eq!(d.body.lines().count(), MAX_BODY_LINES);
    }

    #[test]
    fn several_definitions_and_unreadable_files() {
        let text = "impl A {\n    fn new() {}\n}\nimpl B {\n    fn new() {}\n}\n";
        let lines: Vec<_> = defs("a.rs", text, "new").iter().map(|d| d.line).collect();
        assert_eq!(lines, [2, 5]);
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("b.rs");
        std::fs::write(&bin, b"fn new() {}\0").unwrap();
        assert!(file_definitions(&bin, "new").is_empty());
        assert!(file_definitions(&dir.path().join("none.rs"), "new").is_empty());
    }
}
