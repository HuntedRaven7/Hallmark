//! Lightweight, allocation-bounded syntax highlighting for diff lines.
//!
//! Produces sorted, disjoint paint-only [`ColorSpan`]s over UTF-8 byte offsets, which Rune renders
//! with `.color_spans_shared(..)` on a `text` element. No file I/O or external lexer is involved,
//! so highlighting a virtualized window of diff rows stays cheap on every frame.

use std::rc::Rc;

use rune::{Color, ColorSpan, tok};

/// Palette used for syntax tokens.
#[derive(Clone, Copy, Debug)]
pub struct SyntaxTheme {
    pub keyword: Color,
    pub string: Color,
    pub comment: Color,
    pub number: Color,
    pub type_name: Color,
    pub attribute: Color,
    pub punctuation: Color,
}

impl Default for SyntaxTheme {
    fn default() -> Self {
        Self {
            keyword: tok::accent(5, true),
            string: tok::accent(3, true),
            comment: tok::accent(1, true).alpha(0.8),
            number: tok::accent(4, true),
            type_name: tok::accent(6, true),
            attribute: tok::accent(2, true),
            punctuation: Color::srgb_u8(148, 163, 184),
        }
    }
}

/// Maps a repo-relative path to a language tag used by [`highlight_line`].
pub fn language_for_path(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    match ext {
        "rs" => "rust",
        "py" => "python",
        "toml" => "toml",
        "json" => "json",
        "md" | "markdown" => "markdown",
        "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" => "javascript",
        "sh" | "bash" | "zsh" => "shell",
        "yml" | "yaml" => "yaml",
        "c" | "h" | "cpp" | "hpp" | "go" | "java" | "cs" => "c",
        "sql" => "sql",
        "rb" => "ruby",
        _ => "plain",
    }
}

fn comment_marker(lang: &str) -> Option<&'static str> {
    match lang {
        "rust" | "javascript" | "c" | "go" | "java" | "cs" => Some("//"),
        "python" | "toml" | "shell" | "yaml" | "ruby" => Some("#"),
        "sql" => Some("--"),
        _ => None,
    }
}

fn is_keyword(lang: &str, word: &str) -> bool {
    const COMMON: &[&str] = &[
        "if", "else", "for", "while", "return", "break", "continue", "true", "false", "null",
        "None", "Some", "Ok", "Err", "self", "Self", "in", "match", "switch", "case", "default",
    ];
    const RUST: &[&str] = &[
        "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "use", "mod", "const",
        "static", "type", "where", "async", "await", "move", "ref", "dyn", "unsafe", "crate",
        "super", "as", "loop", "yield",
    ];
    const PYTHON: &[&str] = &[
        "def", "class", "import", "from", "as", "with", "try", "except", "finally", "raise",
        "pass", "lambda", "and", "or", "not", "is", "del", "global",
    ];
    const JS: &[&str] = &[
        "function",
        "const",
        "var",
        "class",
        "import",
        "export",
        "from",
        "new",
        "throw",
        "try",
        "catch",
        "finally",
        "extends",
        "interface",
        "typeof",
        "instanceof",
        "void",
        "delete",
    ];
    const SHELL: &[&str] = &[
        "if", "then", "fi", "for", "do", "done", "case", "esac", "function", "local", "export",
    ];

    COMMON.contains(&word)
        || match lang {
            "rust" => RUST.contains(&word),
            "python" => PYTHON.contains(&word),
            "javascript" => JS.contains(&word),
            "shell" => SHELL.contains(&word),
            _ => false,
        }
}

fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic()
}

fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphanumeric()
}

/// Highlights one line of `lang` into paint-only colour spans over UTF-8 byte ranges.
pub fn highlight_line(line: &str, lang: &str, theme: &SyntaxTheme) -> Rc<[ColorSpan]> {
    if lang == "plain" || line.is_empty() {
        return Rc::from([]);
    }
    let bytes = line.as_bytes();
    let mut spans: Vec<ColorSpan> = Vec::new();
    let mut i = 0;
    let marker = comment_marker(lang);
    while i < bytes.len() {
        let ch = line[i..].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        let color = if let Some(m) = marker
            && bytes[i..].starts_with(m.as_bytes())
        {
            i = bytes.len();
            Some(theme.comment)
        } else if lang == "rust" && ch == '#' && bytes.get(i + 1) == Some(&b'[') {
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            Some(theme.attribute)
        } else if matches!(ch, '"' | '\'' | '`') {
            let quote = ch as u8;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            Some(theme.string)
        } else if ch.is_ascii_digit() {
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            Some(theme.number)
        } else if is_ident_start(ch) {
            while i < bytes.len() && is_ident_continue(bytes[i] as char) {
                i += 1;
            }
            let word = &line[start..i];
            if is_keyword(lang, word) {
                Some(theme.keyword)
            } else if word.starts_with(|c: char| c.is_ascii_uppercase()) {
                Some(theme.type_name)
            } else {
                None
            }
        } else {
            i += ch.len_utf8();
            Some(theme.punctuation)
        };
        if let Some(color) = color
            && i > start
        {
            spans.push(ColorSpan::new(
                start.min(u32::MAX as usize) as u32,
                i.min(u32::MAX as usize) as u32,
                color,
            ));
        }
    }
    Rc::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_extensions_to_languages() {
        assert_eq!(language_for_path("src/repo.rs"), "rust");
        assert_eq!(language_for_path("Cargo.toml"), "toml");
        assert_eq!(language_for_path("README.md"), "markdown");
        assert_eq!(language_for_path("LICENSE"), "plain");
    }

    #[test]
    fn produces_sorted_disjoint_utf8_spans() {
        let theme = SyntaxTheme::default();
        let line = "    pub fn café() -> Result<(), Error> { // ok \"text\"\n";
        let spans = highlight_line(line, "rust", &theme);
        assert!(!spans.is_empty());
        for w in spans.windows(2) {
            assert!(w[0].end <= w[1].start, "spans must be sorted and disjoint");
        }
        for span in spans.iter() {
            let (a, b) = (span.start as usize, span.end as usize);
            assert!(line.is_char_boundary(a) && line.is_char_boundary(b));
        }
        assert!(
            spans
                .iter()
                .any(|s| &line[s.start as usize..s.end as usize] == "pub")
        );
        assert!(
            spans
                .iter()
                .any(|s| &line[s.start as usize..s.end as usize] == "Result")
        );
    }
}
