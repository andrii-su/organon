//! Matching lines for search hits, like `grep -n -C2`.
//!
//! A path alone makes an agent open the file to find the line it needs
//! (the owner's live runs: whole-file reads of 17–32K characters to find 10
//! lines). Each hit instead carries its best matching lines with line
//! numbers and a little context, so most questions end at the search.

use std::io::Read;
use std::path::Path;

/// Matching lines listed per file.
pub const MAX_MATCHES: usize = 3;
/// Context lines on each side of a match, by default and at most.
pub const DEFAULT_CONTEXT: usize = 2;
pub const MAX_CONTEXT: usize = 5;
/// Characters kept of each line.
const MAX_LINE_CHARS: usize = 200;
/// Files larger than this are not scanned.
const MAX_FILE_BYTES: u64 = 512 * 1024;
/// Characters of matching lines in one answer, over all hits; later hits
/// keep only their path.
pub const MAX_TOTAL_CHARS: usize = 4_000;

/// Keywords that start a definition: on equal term matches such a line wins,
/// since "where is X" usually means "where is X defined".
const DEFINITION_KEYWORDS: &[&str] = &[
    "fn",
    "def",
    "class",
    "struct",
    "enum",
    "trait",
    "impl",
    "type",
    "const",
    "static",
    "let",
    "function",
    "interface",
    "mod",
    "macro_rules!",
];
/// Words that may precede a definition keyword.
const DEFINITION_PREFIXES: &[&str] = &[
    "pub",
    "pub(crate)",
    "pub(super)",
    "async",
    "export",
    "default",
    "unsafe",
    "extern",
];

/// Words that say nothing about where code lives.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "do", "does", "for", "from", "how", "in",
    "is", "it", "of", "on", "or", "the", "this", "to", "what", "when", "where", "which", "who",
    "why", "with",
];

/// Lowercase search terms of a query, without stop words (all words when
/// the query has nothing else).
pub fn query_terms(query: &str) -> Vec<String> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let mut terms: Vec<String> = words
        .iter()
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .cloned()
        .collect();
    if terms.is_empty() {
        terms = words;
    }
    let mut seen = std::collections::HashSet::new();
    terms.retain(|t| seen.insert(t.clone()));
    terms
}

/// Whether `line` (lowercase) contains `term`, or its singular for a plural
/// (`levels` finds `level`).
fn contains_term(line: &str, term: &str) -> bool {
    line.contains(term)
        || (term.len() > 3 && term.ends_with('s') && line.contains(&term[..term.len() - 1]))
}

/// Whether a line starts a definition (`pub(crate) fn x`, `def x`, `let x =`).
fn is_definition(line: &str) -> bool {
    let mut words = line.split_whitespace();
    loop {
        match words.next() {
            Some(word) if DEFINITION_PREFIXES.contains(&word) => continue,
            Some(word) => return DEFINITION_KEYWORDS.contains(&word),
            None => return false,
        }
    }
}

/// The best matching lines of `text` in grep format: `12:text` for a
/// match, `11-text` for context, `--` between separate blocks.
///
/// Lines matching the most distinct terms win, then definitions, then
/// earlier lines; at most [`MAX_MATCHES`].
pub fn matching_lines(text: &str, terms: &[String], context: usize) -> Vec<String> {
    if terms.is_empty() {
        return Vec::new();
    }
    let context = context.min(MAX_CONTEXT);
    let lines: Vec<&str> = text.lines().collect();
    let mut scored: Vec<(usize, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let lower = line.to_lowercase();
            let terms_found = terms.iter().filter(|t| contains_term(&lower, t)).count();
            let score = terms_found * 2 + usize::from(is_definition(line));
            (terms_found > 0).then_some((i, score))
        })
        .collect();
    // Best first, earlier lines on ties; then back in file order.
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut matches: Vec<usize> = scored
        .into_iter()
        .take(MAX_MATCHES)
        .map(|(i, _)| i)
        .collect();
    matches.sort_unstable();

    let mut out = Vec::new();
    let mut shown_to: Option<usize> = None; // last line index already printed
    for &m in &matches {
        let start = m.saturating_sub(context);
        let end = (m + context).min(lines.len().saturating_sub(1));
        let from = match shown_to {
            Some(last) if start <= last + 1 => last + 1,
            Some(_) => {
                out.push("--".to_string());
                start
            }
            None => start,
        };
        for (i, line) in lines.iter().enumerate().take(end + 1).skip(from) {
            let sep = if matches.binary_search(&i).is_ok() {
                ':'
            } else {
                '-'
            };
            let shown = if sep == ':' {
                clip_around(line, terms)
            } else {
                clip(line)
            };
            out.push(format!("{}{sep}{shown}", i + 1));
        }
        shown_to = Some(shown_to.map_or(end, |last| last.max(end)));
    }
    out
}

/// Matching lines of the file at `path`; empty for binary, very large or
/// unreadable files.
pub fn file_matching_lines(path: &Path, terms: &[String], context: usize) -> Vec<String> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    if !file.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES) {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.take(MAX_FILE_BYTES).read_to_end(&mut bytes).is_err() || bytes.contains(&0) {
        return Vec::new();
    }
    // Lossy: a Latin-1 file still shows its matching lines.
    matching_lines(&String::from_utf8_lossy(&bytes), terms, context)
}

/// A match line cut to [`MAX_LINE_CHARS`] around its first term, so a long
/// (minified, JSON, prose) line still shows the match.
fn clip_around(line: &str, terms: &[String]) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let lower: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let first = terms
        .iter()
        .filter_map(|t| {
            let t: Vec<char> = t.chars().collect();
            lower
                .windows(t.len().max(1))
                .position(|w| w == t.as_slice())
        })
        .min()
        .unwrap_or(0);
    let start = first
        .saturating_sub(MAX_LINE_CHARS / 4)
        .min(chars.len() - MAX_LINE_CHARS);
    let end = start + MAX_LINE_CHARS;
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn clip(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    line.chars()
        .take(MAX_LINE_CHARS)
        .chain(std::iter::once('…'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(q: &str) -> Vec<String> {
        query_terms(q)
    }

    #[test]
    fn repeated_words_are_one_term_and_long_lines_show_the_match() {
        assert_eq!(terms("risk level risk"), ["risk", "level"]);
        let line = format!("{}needle{}", "a".repeat(500), "b".repeat(500));
        let out = matching_lines(&line, &terms("needle"), 0);
        assert_eq!(out.len(), 1);
        assert!(
            out[0].starts_with("1:…") && out[0].ends_with('…'),
            "{}",
            out[0]
        );
        assert!(out[0].contains("needle"));
        assert!(out[0].chars().count() <= MAX_LINE_CHARS + 4);
    }

    #[test]
    fn query_terms_drop_stop_words_and_punctuation() {
        assert_eq!(
            terms("Where are impact risk levels computed?"),
            ["impact", "risk", "levels", "computed"]
        );
        assert_eq!(terms("risk_level"), ["risk_level"]);
        assert_eq!(terms("`*.pem`"), ["pem"]);
        // Only stop words: keep them rather than search for nothing.
        assert_eq!(terms("what is it"), ["what", "is", "it"]);
    }

    #[test]
    fn best_lines_with_context_in_grep_format() {
        let text =
            "a\nb\nfn impact_risk_level(total: usize) {\n    match total {\nc\nd\ne\nf\n// risk\n";
        let lines = matching_lines(text, &terms("impact risk levels"), 1);
        assert_eq!(
            lines,
            [
                "2-b",
                "3:fn impact_risk_level(total: usize) {",
                "4-    match total {",
                "--",
                "8-f",
                "9:// risk",
            ]
        );
    }

    #[test]
    fn definitions_win_ties() {
        let text = "x.risk_level = 1;\nlet y = risk_level;\nfoo(risk_level);\nbar(risk_level);\npub(crate) fn impact_risk_level(t: usize) {\n";
        let lines = matching_lines(text, &terms("risk_level"), 0);
        assert_eq!(
            lines,
            [
                "1:x.risk_level = 1;",
                "2:let y = risk_level;",
                "--",
                "5:pub(crate) fn impact_risk_level(t: usize) {",
            ]
        );
        assert!(is_definition("    pub async fn run() {"));
        assert!(is_definition("class Store:"));
        assert!(!is_definition("    risk_level: impact_risk_level(n),"));
    }

    #[test]
    fn overlapping_windows_merge_and_matches_are_capped() {
        let text = "pem\npem\nx\npem\npem\n";
        let lines = matching_lines(text, &terms("pem"), 1);
        // The first three matches (all score 1), context merged, no "--".
        assert_eq!(lines, ["1:pem", "2:pem", "3-x", "4:pem", "5-pem"]);
    }

    #[test]
    fn no_terms_or_no_match_gives_nothing_and_long_lines_are_cut() {
        assert!(matching_lines("abc\n", &[], 2).is_empty());
        assert!(matching_lines("abc\n", &terms("zzz"), 2).is_empty());
        let long = format!("pem {}\n", "x".repeat(400));
        let lines = matching_lines(&long, &terms("pem"), 0);
        assert_eq!(lines[0].chars().count(), "1:".len() + MAX_LINE_CHARS + 1);
    }

    #[test]
    fn binary_and_missing_files_give_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("a.bin");
        std::fs::write(&bin, b"pem\0pem").unwrap();
        assert!(file_matching_lines(&bin, &terms("pem"), 2).is_empty());
        assert!(file_matching_lines(&dir.path().join("none"), &terms("pem"), 2).is_empty());
        let text = dir.path().join("a.rs");
        std::fs::write(&text, "x\n\"*.pem\",\n").unwrap();
        assert_eq!(
            file_matching_lines(&text, &terms("pem"), 0),
            ["2:\"*.pem\","]
        );
    }
}
