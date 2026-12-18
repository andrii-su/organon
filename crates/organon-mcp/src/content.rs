//! Line windows over file text for `get_file_content`.
//!
//! Agents read a file in windows: whole small files, or a line range of a
//! large one. A window never ends mid-line and says where the next one starts,
//! so a truncated read is visible instead of silently cut.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Default cap on returned characters (~1.5k tokens). Agents that read
/// whole files by default paid 17-32K chars per read in live runs; a
/// truncated window says how to get the rest (see [`FileContent::hint`]).
pub const DEFAULT_MAX_CHARS: usize = 6_000;
/// Hard cap, whatever the caller asks for.
pub const MAX_MAX_CHARS: usize = 100_000;
/// Bytes sniffed for a NUL to tell binary files (PDF, images) from text.
const SNIFF_BYTES: usize = 8192;

/// Which part of a file to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowRequest {
    /// First line, 1-based (default 1).
    pub start_line: usize,
    /// Last line, inclusive (default: end of file).
    pub end_line: Option<usize>,
    /// Character cap; the window ends at the last whole line that fits (at
    /// least one line, cut if that line alone is longer).
    pub max_chars: usize,
    /// Prefix each line with its number and a tab, like `cat -n`.
    pub line_numbers: bool,
}

impl Default for WindowRequest {
    fn default() -> Self {
        Self {
            start_line: 1,
            end_line: None,
            max_chars: DEFAULT_MAX_CHARS,
            line_numbers: false,
        }
    }
}

/// Text of a file window plus where it sits in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileContent {
    pub path: String,
    pub content: String,
    /// Characters in `content`.
    pub chars: usize,
    /// First and last line in `content` (1-based, inclusive); 0 when empty.
    pub start_line: usize,
    pub end_line: usize,
    /// Lines in the whole file (in the extracted text, for PDFs).
    pub total_lines: usize,
    /// True when lines after `end_line` exist but were left out.
    pub truncated: bool,
    /// Pass as `start_line` to read on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_start_line: Option<usize>,
    /// How to get the rest of a truncated window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Read a window from a text stream; `None` when it is not UTF-8 text.
pub fn window_from_reader(
    path: &str,
    reader: impl BufRead,
    req: WindowRequest,
) -> Option<FileContent> {
    let start = req.start_line.max(1);
    let end = req.end_line.unwrap_or(usize::MAX).max(start);
    let max_chars = req.max_chars.clamp(1, MAX_MAX_CHARS);
    let mut content = String::new();
    let mut chars = 0usize;
    let (mut first, mut last, mut total) = (0usize, 0usize, 0usize);
    let mut cut_at: Option<usize> = None;
    for line in reader.lines() {
        let line = line.ok()?;
        total += 1;
        if total < start || total > end || cut_at.is_some() {
            continue;
        }
        let rendered = if req.line_numbers {
            format!("{total}\t{line}\n")
        } else {
            format!("{line}\n")
        };
        let len = rendered.chars().count();
        if chars + len > max_chars {
            if first == 0 {
                // A single line longer than the cap: return its head.
                content.extend(rendered.chars().take(max_chars));
                chars = max_chars;
                first = total;
                last = total;
                cut_at = Some(total + 1);
            } else {
                cut_at = Some(total);
            }
            continue;
        }
        content.push_str(&rendered);
        chars += len;
        if first == 0 {
            first = total;
        }
        last = total;
    }
    let next_start_line = cut_at.filter(|next| *next <= total.min(end));
    Some(FileContent {
        path: path.to_string(),
        content,
        chars,
        start_line: first,
        end_line: last,
        total_lines: total,
        truncated: next_start_line.is_some(),
        hint: next_start_line.map(|next| {
            format!(
                "cut at {max_chars} chars: read on with start_line={next}, ask for a line range \
                 or one function or class (`symbol`), or raise max_chars (up to {MAX_MAX_CHARS})"
            )
        }),
        next_start_line,
    })
}

/// Read a window of a plain text file; `None` for binary or non-UTF-8 files,
/// which need the Python extractor.
pub fn read_text_window(path: &Path, req: WindowRequest) -> std::io::Result<Option<FileContent>> {
    let mut file = std::fs::File::open(path)?;
    let mut head = vec![0u8; SNIFF_BYTES];
    let n = read_up_to(&mut file, &mut head)?;
    head.truncate(n);
    if head.contains(&0) {
        return Ok(None);
    }
    let reader = BufReader::new(std::io::Cursor::new(head).chain(file));
    Ok(window_from_reader(&path.to_string_lossy(), reader, req))
}

fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(text: &str, req: WindowRequest) -> FileContent {
        window_from_reader("f", text.as_bytes(), req).unwrap()
    }

    const TEN: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";

    #[test]
    fn whole_small_file() {
        let w = window(TEN, WindowRequest::default());
        assert_eq!((w.start_line, w.end_line, w.total_lines), (1, 10, 10));
        assert!(!w.truncated);
        assert_eq!(w.next_start_line, None);
        assert_eq!(w.content, TEN);
        assert_eq!(w.chars, TEN.len());
    }

    #[test]
    fn line_range_is_inclusive() {
        let req = WindowRequest {
            start_line: 3,
            end_line: Some(4),
            ..Default::default()
        };
        let w = window(TEN, req);
        assert_eq!(w.content, "l3\nl4\n");
        assert_eq!((w.start_line, w.end_line, w.total_lines), (3, 4, 10));
        // Lines after the requested range are not "truncated".
        assert!(!w.truncated && w.hint.is_none());
    }

    #[test]
    fn cap_ends_at_a_whole_line_and_points_to_the_next() {
        let req = WindowRequest {
            max_chars: 10,
            ..Default::default()
        };
        let w = window(TEN, req);
        assert_eq!(w.content, "l1\nl2\nl3\n");
        assert!(w.truncated);
        let hint = w.hint.as_deref().unwrap();
        assert!(
            hint.contains("start_line=4") && hint.contains("symbol"),
            "{hint}"
        );
        assert_eq!(w.next_start_line, Some(4));
        let next = window(
            TEN,
            WindowRequest {
                start_line: 4,
                ..req
            },
        );
        assert_eq!(next.content, "l4\nl5\nl6\n");
    }

    #[test]
    fn cap_inside_a_range_still_reports_truncation() {
        let req = WindowRequest {
            start_line: 2,
            end_line: Some(9),
            max_chars: 6,
            ..Default::default()
        };
        let w = window(TEN, req);
        assert_eq!(w.content, "l2\nl3\n");
        assert_eq!(w.next_start_line, Some(4));
    }

    #[test]
    fn a_long_line_alone_is_cut_to_the_cap() {
        let req = WindowRequest {
            max_chars: 4,
            ..Default::default()
        };
        let w = window("abcdefgh\nnext\n", req);
        assert_eq!(w.content, "abcd");
        assert_eq!(w.next_start_line, Some(2));
    }

    #[test]
    fn line_numbers_are_optional() {
        let req = WindowRequest {
            start_line: 9,
            line_numbers: true,
            ..Default::default()
        };
        assert_eq!(window(TEN, req).content, "9\tl9\n10\tl10\n");
    }

    #[test]
    fn start_past_the_end_is_empty() {
        let req = WindowRequest {
            start_line: 50,
            ..Default::default()
        };
        let w = window(TEN, req);
        assert_eq!(
            (w.content.as_str(), w.start_line, w.total_lines),
            ("", 0, 10)
        );
        assert!(!w.truncated);
    }

    #[test]
    fn binary_and_non_utf8_files_are_left_to_the_extractor() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("a.pdf");
        std::fs::write(&bin, b"%PDF\0\x01").unwrap();
        assert_eq!(
            read_text_window(&bin, WindowRequest::default()).unwrap(),
            None
        );
        let latin1 = dir.path().join("b.txt");
        std::fs::write(&latin1, b"caf\xe9\n").unwrap();
        assert_eq!(
            read_text_window(&latin1, WindowRequest::default()).unwrap(),
            None
        );
        let text = dir.path().join("c.rs");
        std::fs::write(&text, "fn main() {}\n").unwrap();
        let w = read_text_window(&text, WindowRequest::default())
            .unwrap()
            .unwrap();
        assert_eq!(w.content, "fn main() {}\n");
    }
}
