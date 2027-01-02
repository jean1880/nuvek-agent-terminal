use std::collections::{BTreeMap, BTreeSet};

use super::kept_tests::is_test_name;
use super::rust_tokens::{Kind, Tokens};

const MOST_WRITTEN: usize = 32 * 1024 * 1024;
const SHOWN_BEFORE: usize = 24;
const SHOWN: usize = 90;
const TEST_ATTRIBUTES: [&str; 4] = ["test", "rstest", "proptest", "test_case"];
const LISTS: [&str; 6] = ["derive", "allow", "expect", "warn", "deny", "forbid"];
const NO_TEST: [&str; 41] = [
    "allow",
    "expect",
    "warn",
    "deny",
    "forbid",
    "cfg",
    "cfg_attr",
    "inline",
    "cold",
    "must_use",
    "deprecated",
    "doc",
    "track_caller",
    "target_feature",
    "no_mangle",
    "export_name",
    "link_section",
    "link_name",
    "link",
    "used",
    "repr",
    "non_exhaustive",
    "derive",
    "automatically_derived",
    "macro_use",
    "macro_export",
    "path",
    "no_implicit_prelude",
    "unsafe",
    "ignore",
    "should_panic",
    "proc_macro",
    "proc_macro_derive",
    "proc_macro_attribute",
    "panic_handler",
    "async_trait",
    "async_trait::async_trait",
    "instrument",
    "tracing::instrument",
    "tokio::main",
    "rustfmt::skip",
];
const BUILD_MACROS: [&str; 3] = ["cfg", "include", "macro_rules"];

/// How the parts under one name are merged when both sides changed them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Merge {
    Never,
    OnlyAdded,
    EachAlone,
}

/// A part of a Rust file that decides what its tests are, do or need.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    name: String,
    text: String,
    merge: Merge,
    ordered: bool,
    test: bool,
}

/// The parts of one Rust file an answer has to keep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Parts(Vec<Part>);

/// How often each text may stand under one name.
type Counts = BTreeMap<String, (usize, usize)>;

/// What an answer's Rust file must hold, no more and no less.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Expected {
    counts: BTreeMap<String, Counts>,
    orders: Vec<Vec<(String, String)>>,
    tests: bool,
}

/// An item's head: what it is, its name, and where its body and the item end.
struct Head {
    word: String,
    name: String,
    body: Option<usize>,
    end: usize,
}

/// Reads the parts of a Rust file from its tokens.
struct Reader<'a> {
    tokens: Tokens<'a>,
    renamed: BTreeSet<String>,
    parts: Vec<Part>,
    written: usize,
}

fn odd(at: &str) -> String {
    format!("{at} is no item the queue knows")
}

impl Reader<'_> {
    /// Returns the ranges between the commas of a list.
    fn listed(&self, from: usize, to: usize) -> Vec<(usize, usize)> {
        let (mut out, mut start, mut at) = (Vec::new(), from, from);
        while at < to {
            if self.tokens.is(at, ",") {
                out.push((start, at));
                start = at + 1;
            }
            at = self.tokens.close(at) + 1;
        }
        out.push((start, to));
        out.retain(|(from, to)| from < to);
        out
    }

    /// Returns where an attribute's brackets open when one starts at `at`.
    fn attribute(&self, at: usize) -> Option<usize> {
        let open = at + 1 + usize::from(self.tokens.is(at + 1, "!"));
        (self.tokens.is(at, "#") && self.tokens.is(open, "[")).then_some(open)
    }

    /// Returns an attribute's path, and the range inside its brackets if it has any.
    fn path_of(&self, from: usize, to: usize) -> (String, Option<(usize, usize)>) {
        let ends = |at: &usize| self.tokens.is(*at, "=") || self.tokens.all[*at].kind == Kind::Open;
        let end = (from..to).find(ends).unwrap_or(to);
        let inside =
            (end < to && !self.tokens.is(end, "=")).then(|| (end + 1, self.tokens.close(end)));
        (self.tokens.path(from, end), inside)
    }

    /// Returns whether a condition names `test` other than as `not(test)`.
    fn names_test(&self, from: usize, to: usize) -> bool {
        (from..to).any(|at| {
            let not = at >= 2 && self.tokens.is(at - 2, "not") && self.tokens.is(at + 1, ")");
            self.tokens.is(at, "test") && !not
        })
    }

    /// Returns whether an attribute, given by the range in its brackets, makes what it stands on a test.
    fn runs(&self, from: usize, to: usize) -> bool {
        let (path, inside) = self.path_of(from, to);
        if path == "cfg_attr" {
            let listed = inside.map(|(from, to)| self.listed(from, to));
            let mut given = listed.into_iter().flatten().skip(1);
            return given.any(|(from, to)| self.runs(from, to));
        }
        let last = path.rsplit(':').next().unwrap_or_default();
        TEST_ATTRIBUTES.contains(&last)
    }

    /// Returns whether an attribute puts what it stands on among the tests, for `any` other attribute too.
    fn is_test(&self, from: usize, to: usize, any: bool) -> bool {
        let (path, inside) = self.path_of(from, to);
        let (start, end) = inside.unwrap_or((to, to));
        if path == "cfg" {
            return self.names_test(start, end);
        }
        if path == "cfg_attr" {
            let mut given = self.listed(start, end).into_iter().skip(1);
            return given.any(|(from, to)| self.is_test(from, to, any));
        }
        let known = NO_TEST.contains(&path.as_str()) && !self.renamed.contains(&path);
        self.runs(from, to) || (any && !known)
    }

    /// Counts what was written down, and refuses a file that takes far more of it than it is long.
    fn spend(&mut self, bytes: usize) -> Result<(), String> {
        self.written += bytes;
        if self.written > MOST_WRITTEN {
            return Err("it takes too much work to compare".to_owned());
        }
        Ok(())
    }

    fn part(
        &mut self,
        name: String,
        text: String,
        merge: Merge,
        ordered: bool,
        test: bool,
    ) -> Result<(), String> {
        self.spend(name.len() + text.len())?;
        self.parts.push(Part {
            name,
            text,
            merge,
            ordered,
            test,
        });
        Ok(())
    }

    /// Records an attribute of `owner`; one that is a list counts as its members.
    fn record_attribute(&mut self, at: usize, open: usize, owner: &str) -> Result<(), String> {
        let (from, to) = (open + 1, self.tokens.close(open));
        let (path, inside) = self.path_of(from, to);
        let mark = self.tokens.written(at, open);
        let members = match inside.filter(|_| LISTS.contains(&path.as_str())) {
            Some((from, to)) => self
                .listed(from, to)
                .into_iter()
                .map(|(from, to)| format!("{mark}[{path}({})]", self.tokens.written(from, to)))
                .collect(),
            None => vec![format!("{mark}[{}]", self.tokens.written(from, to))],
        };
        for text in members {
            let name = format!("the attributes of {owner}");
            self.part(name, text, Merge::EachAlone, false, false)?;
        }
        Ok(())
    }

    /// Returns where the piece an attribute stands on ends: at its separator, its block or its surroundings.
    fn piece(&self, from: usize, to: usize) -> usize {
        let mut at = from;
        while at < to {
            if let Some(open) = self.attribute(at) {
                at = self.tokens.close(open) + 1;
                continue;
            }
            if self.tokens.all[at].kind == Kind::Close {
                return at;
            }
            let end = self.tokens.close(at) + 1;
            if self.tokens.is(at, "{") || self.tokens.is(at, ";") || self.tokens.is(at, ",") {
                return end;
            }
            at = end;
        }
        to
    }

    /// Records what stands inside ordinary code and still decides what is built.
    fn inside_code(&mut self, from: usize, to: usize, owner: &str) -> Result<(), String> {
        for at in from..to {
            if let Some(open) = self.attribute(at) {
                let close = self.tokens.close(open);
                self.record_attribute(at, open, owner)?;
                if self.is_test(open + 1, close, false) {
                    let text = self.tokens.written(at, self.piece(close + 1, to));
                    let name = format!("the code for tests in {owner}");
                    self.part(name, text, Merge::OnlyAdded, false, true)?;
                }
            }
            let called = self.tokens.word(at).unwrap_or_default();
            if BUILD_MACROS.contains(&called) && self.tokens.is(at + 1, "!") {
                let open = at + 2 + usize::from(self.tokens.word(at + 2).is_some());
                let text = self
                    .tokens
                    .written(at, self.tokens.close(open).min(to - 1) + 1);
                let name = format!("the {called}! calls in {owner}");
                self.part(name, text, Merge::OnlyAdded, false, false)?;
            }
        }
        Ok(())
    }

    /// Records each name a `use` brings in, with what stands before it.
    fn leaves(
        &mut self,
        (from, to): (usize, usize),
        before: &str,
        place: &str,
        test: bool,
    ) -> Result<(), String> {
        let group = (from..to).find(|at| self.tokens.is(*at, "{"));
        let path = format!("{before}{}", self.tokens.written(from, group.unwrap_or(to)));
        self.spend(path.len())?;
        let Some(open) = group else {
            let text = path.strip_suffix("::self").unwrap_or(&path).to_owned();
            let text = text.replace("::self as ", " as ");
            let name = format!("the `use` lines of {place}");
            return self.part(name, text, Merge::EachAlone, false, test);
        };
        if self.tokens.close(open) + 1 != to {
            return Err("a `use` line cannot be read".to_owned());
        }
        for range in self.listed(open + 1, self.tokens.close(open)) {
            self.leaves(range, &path, place, test)?;
        }
        Ok(())
    }

    /// Returns where an item that starts at `at` ends, and where its body opens if it may have one.
    fn ends(&self, at: usize, to: usize, bodied: bool) -> Result<(Option<usize>, usize), String> {
        let mut at = at;
        while at < to {
            if self.tokens.is(at, ";") {
                return Ok((None, at + 1));
            }
            let close = self.tokens.close(at);
            if bodied && self.tokens.is(at, "{") {
                return Ok((Some(at), close + 1));
            }
            at = close + 1;
        }
        Err("an item has no end".to_owned())
    }

    /// Reads the head of the item at `at`, past its attributes.
    fn head(&self, start: usize, to: usize) -> Result<Head, String> {
        let t = &self.tokens;
        let mut at = start;
        if t.is(at, "pub") {
            at += 1;
            if t.is(at, "(") {
                at = t.close(at) + 1;
            }
        } else if t.is(at, ":") && t.is(at + 1, ":") {
            at += 2;
        }
        loop {
            let Some(word) = t.word(at).filter(|_| at < to) else {
                return Err(odd(&t.written(start, (at + 1).min(to))));
            };
            let after = t.word(at + 1);
            let head = |name: &str, (body, end): (Option<usize>, usize)| {
                Ok(Head {
                    word: word.to_owned(),
                    name: name.to_owned(),
                    body,
                    end,
                })
            };
            if word == "macro_rules" && t.is(at + 1, "!") {
                let name = t.word(at + 2).ok_or_else(|| odd("macro_rules!"))?;
                return head(name, self.call_end(at + 3, to)?);
            }
            match word {
                "default" | "async" | "unsafe" | "safe" | "auto" | "gen" if after.is_some() => {}
                "const" if matches!(after, Some("fn" | "unsafe" | "async" | "extern")) => {}
                "extern" if after == Some("crate") => {
                    let end = self.ends(at, to, false)?;
                    return head(&t.written(at, end.1), end);
                }
                "extern" => {
                    let abi = t.all.get(at + 1).is_some_and(|t| t.kind == Kind::Text);
                    at += usize::from(abi);
                    if t.is(at + 1, "{") {
                        return head("block", self.ends(at + 1, to, true)?);
                    }
                }
                "use" | "type" | "const" | "static" => {
                    let name = after.filter(|name| *name != "mut").or(t.word(at + 2));
                    let name = name.unwrap_or_default().to_owned();
                    return head(&name, self.ends(at, to, false)?);
                }
                "mod" | "fn" | "struct" | "enum" | "trait" => {
                    let name = after.ok_or_else(|| odd(word))?;
                    return head(name, self.ends(at, to, true)?);
                }
                "union" | "macro" if after.is_some() => {
                    return head(after.unwrap_or_default(), self.ends(at, to, true)?);
                }
                "impl" => {
                    let end = self.ends(at, to, true)?;
                    return head(&t.written(at + 1, end.0.unwrap_or(end.1)), end);
                }
                _ => {
                    let mut end = at + 1;
                    while t.is(end, ":") && t.is(end + 1, ":") && t.word(end + 2).is_some() {
                        end += 3;
                    }
                    if !t.is(end, "!") {
                        return Err(odd(&t.written(start, end)));
                    }
                    let named = end + 1 + usize::from(t.word(end + 1).is_some());
                    let (body, end_of) = self.call_end(named, to)?;
                    return Ok(Head {
                        word: "!".to_owned(),
                        name: t.written(at, end + 1),
                        body,
                        end: end_of,
                    });
                }
            }
            at += 1;
        }
    }

    /// Returns where a macro call whose brackets open at `open` ends as an item.
    fn call_end(&self, open: usize, to: usize) -> Result<(Option<usize>, usize), String> {
        let t = &self.tokens;
        let close = t.close(open);
        let braces = t.is(open, "{");
        if open >= to || close == open || !(braces || t.is(close + 1, ";")) {
            return Err("a macro call has no end".to_owned());
        }
        Ok((Some(open), close + 1 + usize::from(!braces)))
    }

    /// Returns the attributes that start at `at`, past doc comments, each as where it starts and opens, and where they end.
    fn attributes(&self, at: usize, to: usize) -> (Vec<(usize, usize)>, usize) {
        let (mut found, mut at) = (Vec::new(), at);
        while at < to {
            match self.attribute(at).filter(|open| *open == at + 1) {
                Some(open) => {
                    found.push((at, open));
                    at = self.tokens.close(open) + 1;
                }
                None if self.tokens.doc(at) == Some(false) => at += 1,
                None => break,
            }
        }
        (found, at)
    }

    /// Returns where what starts at `at` ends, if it is an attribute or a doc comment on what it stands in.
    fn inner_end(&self, at: usize) -> Option<usize> {
        match self.attribute(at).filter(|open| *open != at + 1) {
            Some(open) => Some(self.tokens.close(open) + 1),
            None => self.tokens.doc(at)?.then_some(at + 1),
        }
    }

    /// Returns whether a module holds a function that runs as a test itself.
    fn holds_a_test(&self, from: usize, to: usize) -> Result<bool, String> {
        let mut at = from;
        while at < to {
            if let Some(end) = self.inner_end(at) {
                at = end;
                continue;
            }
            if self.tokens.is(at, ";") {
                at += 1;
                continue;
            }
            let (attributes, start) = self.attributes(at, to);
            let head = self.head(start, to)?;
            let mut runs = attributes.iter();
            if head.word == "fn" && runs.any(|(_, o)| self.runs(o + 1, self.tokens.close(*o))) {
                return Ok(true);
            }
            at = head.end;
        }
        Ok(false)
    }

    /// Records the parts of the items between two tokens, all of them when they stand among `tests`.
    fn items(
        &mut self,
        (from, to): (usize, usize),
        place: &str,
        tests: bool,
    ) -> Result<(), String> {
        let mut at = from;
        while at < to {
            if let Some(end) = self.inner_end(at) {
                if let Some(open) = self.attribute(at) {
                    self.record_attribute(at, open, place)?;
                } else if tests {
                    let name = format!("the attributes of {place}");
                    let text = self.tokens.written(at, end);
                    self.part(name, text, Merge::EachAlone, false, true)?;
                }
                at = end;
                continue;
            }
            let (attributes, start) = self.attributes(at, to);
            if start == at && self.tokens.is(at, ";") {
                at += 1;
                continue;
            }
            let head = self.head(start, to)?;
            let (word, name) = (head.word.as_str(), head.name.as_str());
            let marks = |any: bool| {
                let mut all = attributes.iter();
                all.any(|(_, o)| self.is_test(o + 1, self.tokens.close(*o), any))
            };
            let unknown = matches!(word, "fn" | "mod" | "impl" | "trait" | "!");
            let test = tests || marks(unknown);
            let with_docs = test || marks(true);
            let text_to = |end: usize| {
                if with_docs {
                    return self.tokens.written(at, end);
                }
                let marks = attributes.iter();
                let marks =
                    marks.map(|(at, o)| self.tokens.written(*at, self.tokens.close(*o) + 1));
                marks.collect::<String>() + &self.tokens.written(start, end)
            };
            let whole = || text_to(head.end);
            let owner = format!("{word} {name} in {place}");
            match (word, head.body) {
                ("use", _) => {
                    let keyword = (start..head.end).find(|at| self.tokens.is(*at, "use"));
                    let first = keyword.map_or(head.end, |at| at + 1);
                    let before = format!("{} ", text_to(first));
                    self.leaves((first, head.end - 1), &before, place, test)?;
                }
                ("mod", Some(open)) => {
                    let end = self.tokens.close(open);
                    let test = test || is_test_name(name) || self.holds_a_test(open + 1, end)?;
                    let text = text_to(open + 1);
                    self.part(owner, text, Merge::Never, true, test)?;
                    let inner = match place {
                        "the file" => format!("mod {name}"),
                        outer => format!("{outer}::{name}"),
                    };
                    self.items((open + 1, end), &inner, test)?;
                }
                ("mod" | "macro_rules" | "macro", _) => {
                    self.part(owner, whole(), Merge::Never, true, test)?;
                }
                ("!", _) => {
                    let name = format!("the {name} calls in {place}");
                    self.part(name, whole(), Merge::OnlyAdded, true, test)?;
                }
                ("extern", None) => {
                    let name = format!("the `extern crate` lines of {place}");
                    self.part(name, whole(), Merge::EachAlone, false, test)?;
                }
                ("impl" | "extern", _) if test => {
                    self.part(owner, whole(), Merge::OnlyAdded, true, true)?;
                }
                _ if test => self.part(owner, whole(), Merge::Never, true, true)?,
                _ => {
                    self.spend(owner.len())?;
                    self.inside_code(at, head.end, &owner)?;
                }
            }
            at = head.end;
        }
        Ok(())
    }
}

/// Counts the texts under each name, and how the name merges.
fn grouped(parts: &[Part]) -> BTreeMap<&str, (Merge, BTreeMap<&str, usize>)> {
    let mut out: BTreeMap<&str, (Merge, BTreeMap<&str, usize>)> = BTreeMap::new();
    for part in parts {
        let (_, texts) = out
            .entry(&part.name)
            .or_insert_with(|| (part.merge, BTreeMap::new()));
        *texts.entry(&part.text).or_default() += 1;
    }
    out
}

fn exactly(texts: &BTreeMap<&str, usize>) -> Counts {
    texts
        .iter()
        .map(|(text, n)| ((*text).to_owned(), (*n, *n)))
        .collect()
}

/// Merges how often each text stands under one name, or returns nothing when that takes a judgement.
fn merged_counts(
    merge: Merge,
    [base, ours, theirs]: [&BTreeMap<&str, usize>; 3],
) -> Option<Counts> {
    if ours == theirs || theirs == base {
        return Some(exactly(ours));
    }
    if ours == base {
        return Some(exactly(theirs));
    }
    let count = |side: &BTreeMap<&str, usize>, text: &str| side.get(text).copied().unwrap_or(0);
    let keeps = |side| base.iter().all(|(text, n)| count(side, text) >= *n);
    if merge == Merge::Never || (merge == Merge::OnlyAdded && !(keeps(ours) && keeps(theirs))) {
        return None;
    }
    let all: BTreeSet<&&str> = ours.keys().chain(theirs.keys()).collect();
    let counts = all.into_iter().filter_map(|text| {
        let [base, ours, theirs] = [base, ours, theirs].map(|side| count(side, text));
        let (least, most) = match () {
            () if ours == base => (theirs, theirs),
            () if theirs == base => (ours, ours),
            () => (
                ours.min(theirs)
                    .max((ours + theirs).saturating_sub(base).min(ours.max(theirs))),
                ours.max(theirs).max((ours + theirs).saturating_sub(base)),
            ),
        };
        (most > 0).then(|| ((*text).to_string(), (least, most)))
    });
    Some(counts.collect())
}

/// Returns where two texts part, with a little of what stands before.
fn shown(text: &str, other: &str) -> String {
    let same = text
        .char_indices()
        .zip(other.chars())
        .find(|((_, one), other)| one != other)
        .map_or(text.len().min(other.len()), |((at, _), _)| at);
    let from = text.floor_char_boundary(same.saturating_sub(SHOWN_BEFORE));
    let to = text.floor_char_boundary((from + SHOWN).min(text.len()));
    let (before, after) = (
        if from > 0 { "…" } else { "" },
        if to < text.len() { "…" } else { "" },
    );
    format!("`{before}{}{after}`", &text[from..to])
}

impl Parts {
    /// Reads a Rust file, whose every item counts when the whole file is for `tests`, or says why it cannot.
    pub fn of(text: &str, tests: bool) -> Result<Self, String> {
        let tokens = Tokens::of(text).map_err(str::to_owned)?;
        let all = 0..tokens.all.len();
        let renamed = all
            .clone()
            .filter(|at| tokens.is(*at, "as"))
            .filter_map(|at| tokens.word(at + 1).map(str::to_owned))
            .collect();
        let mut reader = Reader {
            tokens,
            renamed,
            parts: Vec::new(),
            written: 0,
        };
        reader.items((all.start, all.end), "the file", tests)?;
        Ok(Self(reader.parts))
    }

    /// Returns whether any of the parts belongs to a test.
    pub fn hold_tests(&self) -> bool {
        self.0.iter().any(|part| part.test)
    }

    /// Returns whether the file takes the module `name` from another file, and if so whether only for tests.
    pub fn takes_module(&self, name: &str) -> Option<bool> {
        let named = format!("mod {name} in ");
        let mut found = self
            .0
            .iter()
            .filter(|part| part.name.starts_with(&named) && part.text.ends_with(';'));
        let first = found.next()?.test;
        Some(first || found.any(|part| part.test))
    }

    fn order(&self) -> Vec<(String, String)> {
        let mut seen = BTreeSet::new();
        self.0
            .iter()
            .filter(|part| part.ordered)
            .map(|part| (part.name.clone(), part.text.clone()))
            .filter(|part| seen.insert(part.clone()))
            .collect()
    }

    /// Returns what a file must hold that should keep just these parts.
    pub fn expected(&self) -> Expected {
        Expected {
            counts: grouped(&self.0)
                .into_iter()
                .map(|(name, (_, texts))| (name.to_owned(), exactly(&texts)))
                .collect(),
            orders: vec![self.order()],
            tests: self.hold_tests(),
        }
    }
}

/// Returns the members of one order that stand in another, in the order of the first.
fn common<'a>(
    one: &'a [(String, String)],
    other: &[(String, String)],
) -> Vec<&'a (String, String)> {
    let other: BTreeSet<&(String, String)> = other.iter().collect();
    one.iter().filter(|part| other.contains(part)).collect()
}

impl Expected {
    /// Merges the parts of two sides, or names what both changed when `by_git` does not settle it either.
    pub fn merged(
        base: &Parts,
        ours: &Parts,
        theirs: &Parts,
        by_git: Option<&[Parts; 2]>,
    ) -> Result<Self, String> {
        let sides = [base, ours, theirs].map(|side| grouped(&side.0));
        let git = by_git.map(|sides| sides.each_ref().map(|side| grouped(&side.0)));
        let names: BTreeSet<&str> = sides.iter().flat_map(|side| side.keys().copied()).collect();
        let none = BTreeMap::new();
        let mut counts = BTreeMap::new();
        for name in names {
            let found = sides.each_ref().map(|side| side.get(name));
            let texts = found.map(|found| found.map_or(&none, |(_, texts)| texts));
            let strictest = found.iter().flatten().map(|(merge, _)| *merge);
            let merge = strictest.min_by_key(|merge| *merge as u8);
            let settled = merged_counts(merge.unwrap_or(Merge::Never), texts).or_else(|| {
                let [one, other] = git.as_ref()?.each_ref().map(|side| side.get(name));
                let (one, other) = (one?, other?);
                (one.1 == other.1).then(|| exactly(&one.1))
            });
            let settled = settled.ok_or_else(|| name.to_owned())?;
            counts.insert(name.to_owned(), settled);
        }
        let [base, one, other] = [base, ours, theirs].map(Parts::order);
        let orders = if common(&one, &other) == common(&other, &one) {
            vec![one, other]
        } else if common(&one, &base) == common(&base, &one) {
            vec![other]
        } else {
            vec![one]
        };
        Ok(Self {
            counts,
            orders,
            tests: ours.hold_tests() || theirs.hold_tests(),
        })
    }

    /// Returns whether any of what must be held belongs to a test.
    pub fn hold_tests(&self) -> bool {
        self.tests
    }

    /// Says how an answer's file differs from what it must hold, if it does.
    pub fn refuses(&self, now: &Parts) -> Option<String> {
        let found = grouped(&now.0);
        let (none, nothing) = (BTreeMap::new(), Counts::new());
        let names: BTreeSet<&str> = found
            .keys()
            .copied()
            .chain(self.counts.keys().map(String::as_str))
            .collect();
        let mut reasons = Vec::new();
        for name in names {
            let kept = self.counts.get(name).unwrap_or(&nothing);
            let (merge, texts) = match found.get(name) {
                Some((merge, texts)) => (*merge, texts),
                None => (Merge::Never, &none),
            };
            let times = |text: &str| texts.get(text).copied().unwrap_or(0);
            let missing = kept.iter().find(|(text, (least, _))| times(text) < *least);
            let extra = texts
                .iter()
                .find(|(text, n)| kept.get(**text).is_none_or(|(_, most)| *n > most));
            let of = name.split(" in ").next().unwrap_or(name);
            reasons.extend(match (missing, extra) {
                (Some((was, _)), Some((is, _))) if merge != Merge::EachAlone => Some((
                    0,
                    format!(
                        "It changed {name}: {} became {}",
                        shown(was, is),
                        shown(is, was)
                    ),
                )),
                (_, Some((is, _))) => {
                    let more = format!("It added to {name} what neither side has there: {is}");
                    Some((1, more))
                }
                (Some((was, _)), None) => Some((
                    2,
                    format!(
                        "It removed {of}, or changed where it stands: {}",
                        shown(was, "")
                    ),
                )),
                (None, None) => None,
            });
        }
        if let Some((_, reason)) = reasons.into_iter().min_by_key(|(rank, _)| *rank) {
            return Some(reason);
        }
        let order = now.order();
        let moved = self.orders.iter().find_map(|kept| {
            let (kept, now) = (common(kept, &order), common(&order, kept));
            let apart = kept.into_iter().zip(now).find(|(kept, now)| kept != now);
            apart.map(|(kept, _)| &kept.0)
        });
        moved.map(|name| format!("It changed the order of its parts: {name}"))
    }
}

#[cfg(test)]
mod tests;
