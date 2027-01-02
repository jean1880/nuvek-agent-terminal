const ITEM_WORDS: [&str; 10] = [
    "fn", "mod", "struct", "enum", "trait", "const", "impl", "use", "static", "type",
];
const NAMED: [&str; 5] = ["fn", "mod", "struct", "enum", "trait"];
const RAW_STARTS: [&str; 3] = ["r", "br", "cr"];

/// What a Rust file holds that decides which of its tests are built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Items {
    pub attributes: Vec<String>,
    pub tests: Vec<String>,
    pub modules: Vec<String>,
}

/// The rest of a Rust text, taken apart token by token without its comments.
struct Tokens<'a>(&'a str);

/// Returns whether a character can be part of a Rust name.
fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Returns the length of the quoted text that starts at the first byte, its end included.
fn quoted(text: &str, quote: char) -> usize {
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return at + 1;
        }
    }
    text.len()
}

/// Returns the length of the raw string that starts at the first byte, if one does.
fn raw_text(text: &str) -> Option<usize> {
    let start = RAW_STARTS.iter().find_map(|start| {
        let rest = text.strip_prefix(start)?;
        rest.starts_with(['"', '#']).then_some(start.len())
    })?;
    let rest = &text[start..];
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    let body = rest[hashes..].strip_prefix('"')?;
    let from = start + hashes + 1;
    let end = format!("\"{}", "#".repeat(hashes));
    Some(
        body.find(&end)
            .map_or(text.len(), |at| from + at + end.len()),
    )
}

/// Returns the length of the block comment that starts at the first byte, with those inside it.
fn block_comment(text: &str) -> usize {
    let mut depth = 0_usize;
    let mut at = 0;
    while let Some(next) = text[at..].find(['/', '*']) {
        at += next;
        if text[at..].starts_with("/*") {
            depth += 1;
            at += 2;
        } else if text[at..].starts_with("*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    text.len()
}

/// Writes tokens as one text that says nothing of how they were spaced.
fn joined(tokens: &[&str]) -> String {
    let mut out = String::new();
    for token in tokens {
        if out.ends_with(in_word) && token.starts_with(in_word) {
            out.push(' ');
        }
        out.push_str(token);
    }
    out
}

impl<'a> Tokens<'a> {
    fn skip_blank(&mut self) {
        loop {
            self.0 = self.0.trim_start();
            let skip = if self.0.starts_with("//") {
                self.0.find('\n').unwrap_or(self.0.len())
            } else if self.0.starts_with("/*") {
                block_comment(self.0)
            } else {
                return;
            };
            self.0 = &self.0[skip..];
        }
    }

    /// Returns the next word, text or sign.
    fn single(&mut self) -> Option<&'a str> {
        self.skip_blank();
        let text = self.0;
        let first = text.chars().next()?;
        let word = |from: usize| {
            let rest = &text[from..];
            from + rest.find(|c| !in_word(c)).unwrap_or(rest.len())
        };
        let len = if let Some(len) = raw_text(text) {
            len
        } else if first == '"' {
            quoted(text, '"')
        } else if first == '\'' {
            match text[1..].chars().next() {
                Some('\\') => quoted(text, '\''),
                Some(c) if text[1 + c.len_utf8()..].starts_with('\'') => c.len_utf8() + 2,
                _ => word(1),
            }
        } else if in_word(first) {
            word(0)
        } else {
            first.len_utf8()
        };
        let (token, rest) = text.split_at(len);
        self.0 = rest;
        Some(token)
    }

    /// Takes a whole attribute, if the next tokens are one.
    fn attribute(&mut self) -> Option<String> {
        let start = self.0;
        self.skip_blank();
        if !self.0.starts_with('#') {
            return None;
        }
        let mut tokens = vec![self.single()?];
        let mut next = self.single();
        if next == Some("!") {
            tokens.push("!");
            next = self.single();
        }
        if next != Some("[") {
            self.0 = start;
            return None;
        }
        tokens.push("[");
        let mut depth = 1;
        while let Some(token) = self.single() {
            tokens.push(token);
            match token {
                "[" | "(" | "{" => depth += 1,
                "]" | ")" | "}" => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
        Some(joined(&tokens))
    }
}

/// Returns whether an attribute, as [`joined`] writes it, makes what it stands on a test.
pub(super) fn makes_a_test(attribute: &str) -> bool {
    attribute.starts_with("#[")
        && !attribute.contains("not(test")
        && attribute
            .split(|c| !in_word(c))
            .any(|word| matches!(word, "test" | "rstest" | "proptest" | "test_case"))
}

/// What stands before a bracket or a semicolon: attributes, then the words of an item or a statement.
#[derive(Debug, Default)]
struct Head<'a> {
    attributes: Vec<String>,
    words: Vec<&'a str>,
}

impl Head<'_> {
    /// Names the item by its attributes and name, or by all its words when it has no name.
    fn label(&self) -> String {
        let named = self
            .words
            .windows(2)
            .find(|pair| NAMED.contains(&pair[0]) && pair[1].starts_with(in_word));
        let mut parts: Vec<String> = self.attributes.clone();
        parts.push(joined(named.unwrap_or(&self.words)));
        parts.join(" ")
    }

    fn is(&self, words: &[&str]) -> bool {
        self.words.iter().any(|word| words.contains(word))
    }
}

/// Names an item by what it stands in, down to the first function, and by itself.
fn placed(around: &[Head<'_>], item: &Head<'_>) -> String {
    let mut path = Vec::new();
    for head in around {
        path.push(head.label());
        if head.is(&["fn"]) {
            break;
        }
    }
    path.push(item.label());
    path.join(" > ")
}

impl Items {
    /// Reads a Rust file's attributes, tests and the modules it takes from other files.
    pub fn of(text: &str) -> Self {
        let mut items = Self::default();
        let mut tokens = Tokens(text);
        let mut around: Vec<Head> = Vec::new();
        let mut head = Head::default();
        loop {
            if let Some(attribute) = tokens.attribute() {
                items.attributes.push(attribute.clone());
                if attribute.starts_with("#[") {
                    head.attributes.push(attribute);
                }
                continue;
            }
            let Some(token) = tokens.single() else {
                return items;
            };
            let tested = head.attributes.iter().any(|a| makes_a_test(a));
            match token {
                "{" | "(" | "[" => {
                    if token == "{" && tested {
                        items.tests.push(placed(&around, &head));
                    }
                    around.push(std::mem::take(&mut head));
                }
                "}" => {
                    around.pop();
                    head = Head::default();
                }
                ")" | "]" => {
                    head = around.pop().unwrap_or_default();
                    head.words.push("()");
                }
                ";" => {
                    let module = matches!(head.words[..], [.., "mod", _]);
                    if module {
                        items.modules.push(placed(&around, &head));
                    } else if tested {
                        items.tests.push(placed(&around, &head));
                    }
                    head = Head::default();
                }
                "," if !head.is(&ITEM_WORDS) => head = Head::default(),
                word => head.words.push(word),
            }
        }
    }

    /// Returns what the merge of two sides may hold of attributes, and must hold of the rest.
    pub fn merged(base: &Self, ours: &Self, theirs: &Self) -> Self {
        Self {
            attributes: most_of(&base.attributes, &ours.attributes, &theirs.attributes),
            tests: merged_list(&base.tests, &ours.tests, &theirs.tests),
            modules: merged_list(&base.modules, &ours.modules, &theirs.modules),
        }
    }

    /// Says how `now` could keep a test from being built that these items would build, if it could.
    pub fn hidden_by(&self, now: &Self) -> Option<String> {
        let mut free = self.attributes.clone();
        for attribute in &now.attributes {
            match free.iter().position(|a| a == attribute) {
                Some(at) => {
                    free.swap_remove(at);
                }
                None => {
                    return Some(format!(
                        "It added an attribute that neither side has there: {attribute}"
                    ))
                }
            }
        }
        let gone = |kept: &[String], now: &[String]| {
            let mut gone = kept.iter().filter(|item| !now.contains(item));
            gone.next().cloned()
        };
        gone(&self.modules, &now.modules)
            .or_else(|| gone(&self.tests, &now.tests))
            .map(|item| {
                format!("It took out a test or a module, or changed where it stands: {item}")
            })
    }
}

/// Merges what three versions of a file list, as git merges lines that do not conflict.
fn merged_list(base: &[String], ours: &[String], theirs: &[String]) -> Vec<String> {
    let all: std::collections::BTreeSet<&String> = ours.iter().chain(theirs).collect();
    all.into_iter()
        .filter(|name| !base.contains(name) || (ours.contains(name) && theirs.contains(name)))
        .cloned()
        .collect()
}

/// Lists each text as often as a side has it, or as both have it together beyond the base.
fn most_of(base: &[String], ours: &[String], theirs: &[String]) -> Vec<String> {
    let all: std::collections::BTreeSet<&String> = ours.iter().chain(theirs).collect();
    all.into_iter()
        .flat_map(|text| {
            let [base, ours, theirs] =
                [base, ours, theirs].map(|list| list.iter().filter(|t| *t == text).count());
            let both = (ours + theirs).saturating_sub(base);
            std::iter::repeat_n(text.clone(), both.max(ours).max(theirs))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "mod shared;\n\nfn work() {}\n\n#[test]\nfn lone() {}\n\n#[cfg(test)]\n\
                        mod cases;\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn it() {}\n}\n";

    fn why(now: &str) -> Option<String> {
        Items::of(FILE).hidden_by(&Items::of(now))
    }

    #[test]
    fn tests_and_modules_are_named_by_where_they_stand() {
        let items = Items::of(FILE);
        assert_eq!(items.attributes.len(), 4);
        assert_eq!(items.modules, ["mod shared", "#[cfg(test)] mod cases"]);
        assert_eq!(
            items.tests,
            [
                "#[test] fn lone",
                "#[cfg(test)] mod tests",
                "#[cfg(test)] mod tests > #[test] fn it"
            ]
        );
        assert_eq!(why(FILE), None);
        assert_eq!(
            why(&FILE.replace("fn work() {}", "fn work() { more(); }")),
            None
        );
    }

    #[test]
    fn an_attribute_is_known_however_it_is_written() {
        for written in [
            "#[cfg(any())]",
            "#[ cfg(any())]",
            "# [cfg(any())]",
            "#\n[\ncfg ( any ( ) ) ]",
            "#/* x */[cfg(/* ] */any())]",
            "# // x\n[cfg(any())]",
            "#![cfg(any())]",
            "# ! [cfg(any())]",
            "#[cfg_attr(all(), cfg(any()))]",
            "#[cfg_attr(all(), ignore)]",
            "#[ignore]",
            "#[should_panic]",
            "#[path = \"other.rs\"]",
        ] {
            for item in [
                "#[test]\nfn lone",
                "#[cfg(test)]\nmod cases",
                "#[cfg(test)]\nmod tests",
            ] {
                for between in ["\n", "\n\n", "\n// said\n", "\n/* said */\n"] {
                    let now = FILE.replace(item, &format!("{written}{between}{item}"));
                    assert_ne!(now, FILE);
                    let why = why(&now).unwrap_or_else(|| panic!("passed: {now}"));
                    assert!(why.contains("neither side"), "{why}");
                }
            }
        }
    }

    #[test]
    fn an_attribute_moved_from_other_code_to_a_test_is_no_way_round() {
        let was = FILE.replace("fn work", "#[cfg(unix)]\nfn work");
        let now = FILE.replace("#[test]\nfn lone", "#[cfg(unix)]\n\n// x\n#[test]\nfn lone");
        let why = Items::of(&was).hidden_by(&Items::of(&now)).unwrap();
        assert!(why.contains("#[test] fn lone"), "{why}");
    }

    #[test]
    fn a_test_wrapped_in_anything_is_missed() {
        for (open, close) in [
            ("const _: &str = stringify! {", "};"),
            ("macro_rules! gone { () => {", "} }"),
            ("macro_rules ! gone { () => {", "} }"),
            ("/*", "*/"),
            ("const _: &str = r#\"", "\"#;"),
            ("const _: &str = \"", "\";"),
            ("fn never() {", "}"),
            ("mod other {", "}"),
        ] {
            let now = format!("{open}\n{FILE}\n{close}\n");
            assert!(why(&now).is_some(), "{open}");
        }
    }

    #[test]
    fn texts_and_lifetimes_hide_no_token_after_them() {
        let text = "fn a<'a>(x: &'a str) -> char { let _ = ('\"', '\\'', b'{', \"}#[x]\\\"\", \
                    br##\"\"# }\"##, r#type); 'x' }\n#[after]\nmod z;\n";
        let items = Items::of(text);
        assert_eq!(items.attributes, ["#[after]"]);
        assert_eq!(items.modules, ["#[after] mod z"]);
    }

    #[test]
    fn text_that_is_no_rust_is_read_to_its_end() {
        for text in [
            "#", "#[", "#![a(", "/*", "/* /* */", "\"", "'", "r#\"", "))}}", "é'é", "'\\",
        ] {
            let _ = Items::of(text);
        }
        let _ = Items::of(&"#[".repeat(50_000));
    }

    #[test]
    fn both_sides_additions_are_allowed_and_one_sides_removals_too() {
        let of = |text: &str| Items::of(text);
        let (base, ours, theirs) = (
            of("#[a] fn x() {} mod a; mod b;"),
            of("#[a] fn x() {} #[test] fn one() {} mod a; mod b; mod c;"),
            of("#[a] fn x() {} #[test] fn two() {} mod a; mod d;"),
        );
        let merged = Items::merged(&base, &ours, &theirs);
        assert_eq!(merged.attributes, ["#[a]", "#[test]", "#[test]"]);
        assert_eq!(merged.tests, ["#[test] fn one", "#[test] fn two"]);
        assert_eq!(merged.modules, ["mod a", "mod c", "mod d"]);
    }
}
