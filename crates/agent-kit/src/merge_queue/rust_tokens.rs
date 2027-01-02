use std::borrow::Cow;

const TEXT_STARTS: [&str; 7] = ["b\"", "c\"", "b'", "br\"", "br#", "cr\"", "cr#"];
const SIGNS: &str = "+-*/%^!&|=<>@.,:;?~$#";
const KEYWORDS: [&str; 36] = [
    "as", "async", "await", "break", "const", "continue", "dyn", "else", "enum", "extern", "false",
    "fn", "for", "gen", "if", "impl", "in", "let", "loop", "macro", "match", "mod", "move", "mut",
    "pub", "ref", "return", "static", "struct", "trait", "true", "type", "unsafe", "use", "where",
    "while",
];

/// What a token is, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Word,
    Number,
    Text,
    Sign,
    Open,
    Close,
}

/// One token of Rust, without the blanks and comments around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Token<'a> {
    pub text: Cow<'a, str>,
    pub kind: Kind,
    touches: bool,
}

/// The tokens of a whole Rust file, and where each bracket closes.
#[derive(Debug, Default)]
pub(super) struct Tokens<'a> {
    pub all: Vec<Token<'a>>,
    closes: Vec<usize>,
}

/// Returns whether Rust skips a character between tokens.
fn is_blank(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{85}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Returns whether a character can be part of a name or a number.
fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_len(text: &str) -> usize {
    text.find(|c| !in_word(c)).unwrap_or(text.len())
}

/// Returns the length of the quoted text that starts at the first byte, or nothing when it has no end.
fn quoted(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return Some(at + 1);
        }
    }
    None
}

/// Returns the length of the block comment that starts at the first byte, with those inside it.
fn block_comment(text: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut at = 0;
    while let Some(next) = text[at..].find(['/', '*']) {
        at += next;
        if text[at..].starts_with("/*") {
            depth += 1;
            at += 2;
        } else if text[at..].starts_with("*/") {
            depth = depth.checked_sub(1)?;
            at += 2;
            if depth == 0 {
                return Some(at);
            }
        } else {
            at += 1;
        }
    }
    None
}

/// Returns the length of the raw text whose hashes start at byte `from`.
fn raw_text(text: &str, from: usize) -> Option<usize> {
    let rest = &text[from..];
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    let body = rest[hashes..].strip_prefix('"')?;
    let end = format!("\"{}", "#".repeat(hashes));
    Some(from + hashes + 1 + body.find(&end)? + end.len())
}

/// Returns the length of the number that starts at the first byte.
fn number(text: &str) -> usize {
    let digit_at = |at: usize| text[at..].starts_with(|c: char| c.is_ascii_digit());
    let mut len = word_len(text);
    if text[len..].starts_with('.') && digit_at(len + 1) {
        len += 1 + word_len(&text[len + 1..]);
    }
    let based = ["0x", "0b", "0o"].iter().any(|base| text.starts_with(base));
    let exponent = !based && text[..len].ends_with(['e', 'E']);
    if exponent && text[len..].starts_with(['+', '-']) && digit_at(len + 1) {
        len += 1 + word_len(&text[len + 1..]);
    }
    len
}

/// Returns the next token's kind and length.
fn next(text: &str) -> Result<(Kind, usize), &'static str> {
    const NO_END: &str = "a text has no end";
    let mut chars = text.chars();
    let first = chars.next().unwrap_or_default();
    if text.starts_with("r\"") || text.starts_with("r#\"") || text.starts_with("r##") {
        return raw_text(text, 1).map(|n| (Kind::Text, n)).ok_or(NO_END);
    }
    if let Some(start) = TEXT_STARTS.iter().find(|start| text.starts_with(**start)) {
        let found = match &start[1..] {
            "\"" => quoted(&text[1..], '"').map(|n| n + 1),
            "'" => quoted(&text[1..], '\'').map(|n| n + 1),
            _ => raw_text(text, 2),
        };
        let len = found.ok_or(NO_END)?;
        if start.starts_with('c') && text[..len].contains('\\') {
            return Err("what a C string holds depends on the edition");
        }
        return Ok((Kind::Text, len));
    }
    if first == '"' {
        return quoted(text, '"').map(|n| (Kind::Text, n)).ok_or(NO_END);
    }
    if first == '\'' {
        let Some(second) = chars.next().filter(|c| *c != '\'' && *c != '\n') else {
            return Err("a quote stands alone");
        };
        if second == '\\' {
            return quoted(text, '\'').map(|n| (Kind::Text, n)).ok_or(NO_END);
        }
        if chars.next() == Some('\'') {
            return Ok((Kind::Text, second.len_utf8() + 2));
        }
        return match word_len(&text[1..]) {
            0 => Err("a quote stands alone"),
            len => Ok((Kind::Word, len + 1)),
        };
    }
    if first.is_ascii_digit() {
        return Ok((Kind::Number, number(text)));
    }
    if in_word(first) {
        let raw = text.strip_prefix("r#").map_or(0, word_len);
        let len = if raw > 0 { raw + 2 } else { word_len(text) };
        return Ok((Kind::Word, len));
    }
    match first {
        '(' | '[' | '{' => Ok((Kind::Open, 1)),
        ')' | ']' | '}' => Ok((Kind::Close, 1)),
        c if SIGNS.contains(c) => Ok((Kind::Sign, 1)),
        _ => Err("a character is no part of Rust"),
    }
}

/// Returns a name as Rust compares it: without `r#`, unless it would read as a keyword then.
fn plain_name(word: &str) -> &str {
    match word.strip_prefix("r#") {
        Some(name) if !KEYWORDS.contains(&name) => name,
        _ => word,
    }
}

impl<'a> Tokens<'a> {
    /// Takes a Rust file apart, or says why that cannot be done with certainty.
    pub fn of(text: &'a str) -> Result<Self, &'static str> {
        let mut out = Self::default();
        let mut open = Vec::new();
        let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
        if let Some(after) = rest.strip_prefix("#!") {
            let first = after.trim_start_matches(is_blank);
            if first.starts_with("//") || first.starts_with("/*") {
                return Err("its first line is hard to tell from an attribute");
            }
            if !first.starts_with('[') {
                rest = after.find('\n').map_or("", |end| &after[end..]);
            }
        }
        let mut touches = false;
        loop {
            let blank = rest.trim_start_matches(is_blank);
            touches &= blank.len() == rest.len();
            rest = blank;
            let comment = if rest.starts_with("//") {
                rest.find('\n').unwrap_or(rest.len())
            } else if rest.starts_with("/*") {
                block_comment(rest).ok_or("a comment has no end")?
            } else {
                0
            };
            if comment > 0 {
                rest = &rest[comment..];
                touches = false;
                continue;
            }
            if rest.is_empty() {
                break;
            }
            let (kind, len) = next(rest)?;
            let (token, after) = rest.split_at(len);
            let at = out.all.len();
            out.closes.push(at);
            match kind {
                Kind::Open => open.push((token, at)),
                Kind::Close => {
                    let (with, from) = open.pop().ok_or("a bracket has no start")?;
                    if !matches!((with, token), ("(", ")") | ("[", "]") | ("{", "}")) {
                        return Err("two brackets do not match");
                    }
                    out.closes[from] = at;
                }
                _ => {}
            }
            out.all.push(Token {
                text: match kind {
                    Kind::Word => plain_name(token).into(),
                    _ => token.into(),
                },
                kind,
                touches,
            });
            touches = true;
            rest = after;
        }
        if open.is_empty() {
            Ok(out)
        } else {
            Err("a bracket has no end")
        }
    }

    /// Returns where the bracket at `at` closes, and `at` itself for any other token.
    pub fn close(&self, at: usize) -> usize {
        self.closes.get(at).copied().unwrap_or(at)
    }

    /// Returns whether the token at `at` is this sign, bracket or word.
    pub fn is(&self, at: usize, text: &str) -> bool {
        self.all
            .get(at)
            .is_some_and(|t| t.kind != Kind::Text && t.text == text)
    }

    /// Returns the word at `at`, if one stands there.
    pub fn word(&self, at: usize) -> Option<&str> {
        let token = self.all.get(at).filter(|t| t.kind == Kind::Word)?;
        Some(&token.text)
    }

    /// Writes tokens so that two texts are the same only when Rust reads the same tokens.
    pub fn written(&self, from: usize, to: usize) -> String {
        let mut out = String::new();
        let mut last: Option<&Token> = None;
        for token in &self.all[from..to] {
            let worded = |t: &Token| matches!(t.kind, Kind::Word | Kind::Number | Kind::Text);
            let split = |t: &Token| matches!(t.text.as_ref(), "," | ";" | "#");
            let apart = last.is_some_and(|last| {
                if last.kind == Kind::Sign && token.kind == Kind::Sign {
                    !token.touches && !split(last) && !split(token)
                } else {
                    (worded(last) && worded(token))
                        || (last.kind == Kind::Number && token.text == ".")
                        || (last.text == "." && token.kind == Kind::Number)
                        || (split(last) && last.text != "#")
                }
            });
            if apart {
                out.push(' ');
            }
            out.push_str(&token.text);
            last = Some(token);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(text: &str) -> String {
        let tokens = Tokens::of(text).unwrap_or_else(|why| panic!("{text}: {why}"));
        tokens.written(0, tokens.all.len())
    }

    #[test]
    fn texts_that_rust_reads_alike_are_written_alike_and_others_are_not() {
        for (one, other) in [
            ("# [ test ]", "#/* x */[test]"),
            ("mod r#checks;", "mod checks ;"),
            ("a(\n  b,\n  c\n)", "a(b, c)"),
            ("/* a /* b */ c */ x", "x // y"),
            ("#![a]", "# ! [a]"),
        ] {
            let same = |text: &str| written(text).replace(' ', "");
            assert_eq!(same(one), same(other), "{one}");
        }
        for (one, other) in [
            ("a && b", "a & &b"),
            ("1.0", "1 . 0"),
            ("b\"x\"", "b \"x\""),
            ("r#\"x\"#", "\"x\""),
            ("r#fn", "fn"),
            ("'a 'b'", "'a' b"),
            ("ab", "a b"),
        ] {
            assert_ne!(written(one), written(other), "{one}");
        }
    }

    #[test]
    fn texts_and_lifetimes_hide_no_token_after_them() {
        let text = "fn a<'a>(x: &'a str) { let _ = ('\"', '\\'', b'{', \"}#[x]\\\"\", \
                    br##\"\"# }\"##, c\"}\", r#type, 1.0e-5, x.0.1, 0..2); 'x' } #[after]";
        let tokens = Tokens::of(text).unwrap();
        let end = tokens.all.len();
        assert_eq!(tokens.written(end - 4, end), "#[after]");
        assert!(tokens.is(end - 5, "}"));
    }

    #[test]
    fn a_text_that_cannot_be_read_with_certainty_is_not_read() {
        for text in [
            "#[",
            "/*",
            "/* /* */",
            "\"",
            "'",
            "r#\"",
            "))",
            "(]",
            "'\\",
            "a \\ b",
            "b'",
            "'''",
            "c\"\\0\"",
            "a\u{a0}b",
            "#! //x\n[a]",
            "`",
        ] {
            assert!(Tokens::of(text).is_err(), "{text}");
        }
        assert!(Tokens::of(&"#[".repeat(50_000)).is_err());
        assert_eq!(written("#!/bin/x }\nfn"), "fn");
    }
}
