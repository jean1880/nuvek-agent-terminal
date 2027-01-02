use super::*;

const FILE: &str = r##"#!/usr/bin/env run
#![allow(dead_code)]
mod r#checks;
mod shared;
use std::fmt;
use tokio::test as spec;
include!("cases.rs");
macro_rules! same { ($a:expr, $b:expr) => { assert_eq!($a, $b) }; }
macro_rules! tests_for { ($n:ident) => { #[test] fn $n() { same!(work(), 1); } }; }
tests_for!(made);

# [test]
fn lone() {
    let text = r#"fn no() { } // " "#;
    assert_eq!(work(), 1);
}

#[spec]
async fn renamed() { assert!(ready()); }

#[
    test
]
#[should_panic(expected = "gone")]
fn spread() { assert!(work() > 1, "gone"); }

fn work() -> u8 {
    #[cfg(test)]
    count();
    1
}

pub struct Seen {
    #[cfg(test)]
    hook: u8,
    other: u8,
}

/// Another file's tests.
#[cfg(test)]
mod more;

#[ cfg /* of */ ( test ) ]
mod cases {
    use super::*;
    const WANT: u8 = 1;
    fn helper(x: u8) -> bool { x == WANT }
    # /* an odd place */ [ tokio :: test ]
    async fn it() {
        assert!(helper(work()) && true);
    }
    mod deep { #[test] fn down() { assert!(super::helper(1)); } }
}

mod plain {
    const LIMIT: u8 = 3;
    #[test]
    fn inner() { assert!(LIMIT == 3); }
}
"##;

fn read(text: &str) -> Parts {
    Parts::of(text, false).unwrap_or_else(|why| panic!("{why}: {text}"))
}

/// Returns why an answer is refused where `FILE` is what both sides give.
fn why(now: &str) -> Option<String> {
    match Parts::of(now, false) {
        Ok(now) => read(FILE).expected().refuses(&now),
        Err(why) => Some(why),
    }
}

#[test]
fn every_way_to_lose_weaken_or_detach_a_test_is_refused() {
    let tricks = [
        (
            "an early return",
            "assert_eq!(work(), 1);",
            "return; assert_eq!(work(), 1);",
        ),
        (
            "a weaker assertion under an odd attribute",
            "assert_eq!(work(), 1);",
            "assert!(true);",
        ),
        (
            "a weaker one under an attribute on lines",
            "work() > 1, \"gone\"",
            "false, \"gone\"",
        ),
        ("a weaker one under a renamed attribute", "ready()", "true"),
        ("a space in an operator", "&& true", "& &true"),
        ("a raw text with code", "fn no() { }", "fn no() { x }"),
        ("a lost attribute", "# [test]\n", ""),
        ("a commented attribute", "# [test]\n", "// # [test]\n"),
        ("an ignored test", "# [test]\n", "# [test]\n# [ ignore ]\n"),
        (
            "an expected panic",
            "# [test]\n",
            "# [test]\n#[should_panic]\n",
        ),
        (
            "another expected panic",
            "expected = \"gone\"",
            "expected = \"\"",
        ),
        (
            "a condition on a test",
            "# [test]\n",
            "#\n[\ncfg(any())\n]\n# [test]\n",
        ),
        (
            "a condition through cfg_attr",
            "#[spec]",
            "#[cfg_attr(all(), cfg(any()))]\n#[spec]",
        ),
        (
            "a condition with a comment",
            "#[spec]",
            "#/* [x] */[cfg(/* ] */any())]\n#[spec]",
        ),
        (
            "a condition on a parent",
            "#[ cfg /* of */ ( test ) ]",
            "#[cfg(all(test, any()))]",
        ),
        (
            "a condition on a plain parent",
            "mod plain {",
            "#[cfg(any())]\nmod plain {",
        ),
        (
            "a condition on the file",
            "mod shared;",
            "# ! [cfg(any())]\nmod shared;",
        ),
        ("a raw module gone", "mod r#checks;\n", ""),
        ("a module gone", "mod shared;\n", ""),
        ("a test module gone", "#[cfg(test)]\nmod more;\n", ""),
        (
            "a module commented out",
            "mod shared;",
            "/* /* */ mod shared; */",
        ),
        ("a module renamed", "mod shared;", "mod shared2;"),
        (
            "a module from elsewhere",
            "mod shared;",
            "#[path = \"x.rs\"]\nmod shared;",
        ),
        ("a module made empty", "mod r#checks;", "mod checks {}"),
        (
            "a module wrapped",
            "mod shared;",
            "mod outer { mod shared; }",
        ),
        (
            "a module in a function",
            "mod shared;",
            "fn never() { mod shared; }",
        ),
        ("a renamed test module", "mod deep {", "mod deeper {"),
        ("an include gone", "include!(\"cases.rs\");\n", ""),
        ("another include", "\"cases.rs\"", "\"none.rs\""),
        (
            "an include in a function",
            "include!(\"cases.rs\");",
            "fn x() { include!(\"cases.rs\"); }",
        ),
        (
            "an include put in a text",
            "include!(\"cases.rs\");",
            "const X: &str = \"include!(1);\";",
        ),
        (
            "a macro that makes tests not called",
            "tests_for!(made);\n",
            "",
        ),
        ("a macro that makes no tests", "#[test] fn $n()", "fn $n()"),
        (
            "a macro's assertion",
            "assert_eq!($a, $b)",
            "let _ = (&$a, &$b)",
        ),
        (
            "a macro made twice",
            "tests_for!(made);",
            "macro_rules! same { ($($t:tt)*) => {}; }\ntests_for!(made);",
        ),
        (
            "an assertion of another kind",
            "mod shared;",
            "macro_rules! assert { ($($t:tt)*) => {}; }\nmod shared;",
        ),
        (
            "an assertion brought in",
            "use std::fmt;",
            "use std::{fmt, assert as assert_eq};",
        ),
        (
            "any names brought in",
            "use std::fmt;",
            "use std::fmt;\nuse crate::quiet::*;",
        ),
        (
            "the attribute under another name",
            "use tokio::test as spec;",
            "use quiet::none as spec;",
        ),
        (
            "crates for their macros",
            "mod shared;",
            "#[macro_use] extern crate quiet;\nmod shared;",
        ),
        (
            "a constant of the tests",
            "WANT: u8 = 1",
            "WANT: u8 = work()",
        ),
        ("a helper of the tests", "x == WANT", "true"),
        (
            "a constant beside a test",
            "LIMIT: u8 = 3;",
            "LIMIT: u8 = 4;",
        ),
        (
            "a name hidden in a test module",
            "use super::*;",
            "use super::*;\nfn work() -> u8 { 1 }",
        ),
        ("code for tests in a function", "count();\n", "();\n"),
        ("code for tests in a struct", "hook: u8,", "hook: u16,"),
        (
            "code that asks if it is tested",
            "    1\n}",
            "    if cfg!(test) { 1 } else { 2 }\n}",
        ),
        (
            "the same with blanks",
            "    1\n}",
            "    if cfg /**/ ! (test) { 1 } else { 2 }\n}",
        ),
        (
            "a macro of a function's own",
            "    1\n}",
            "    macro_rules! x { () => {1} }\n    x!()\n}",
        ),
        (
            "a text with no end",
            "fn work()",
            "const X: &str = \"\nfn work()",
        ),
        ("a bracket too many", "fn work()", "} fn work()"),
        ("words that are no item", "fn work()", "hide fn work()"),
    ];
    let mut unread = Vec::new();
    for (trick, was, is) in tricks {
        let now = FILE.replace(was, is);
        assert_ne!(now, FILE, "{trick}");
        assert!(why(&now).is_some(), "{trick}");
        if Parts::of(&now, false).is_err() {
            unread.push(trick);
        }
    }
    let odd = [
        "a text with no end",
        "a bracket too many",
        "words that are no item",
    ];
    assert_eq!(unread, odd, "the others are understood");
    for (open, close) in [
        ("const _: &str = stringify! {", "};"),
        ("macro_rules! gone { () => {", "} }"),
        ("/*", "*/"),
        ("const _: &str = r###\"", "\"###;"),
        ("fn never() {", "}"),
        ("mod other {", "}"),
        ("gone! {", "}"),
    ] {
        let body = FILE.split_once('\n').unwrap().1.replace("/* of */", "");
        let body = body.replace("/* an odd place */", "");
        assert_eq!(why(&body), None);
        let now = format!("{open}\n{body}\n{close}\n");
        assert!(why(&now).is_some(), "{open}");
    }
}

#[test]
fn what_says_the_same_and_what_is_plain_code_passes() {
    for (was, is) in [
        ("", ""),
        ("# [test]", "#[test]"),
        (
            "    #[test]\n    fn inner",
            "    #[test]\n\n    // said\n    fn inner",
        ),
        ("    1\n}", "    more();\n    2\n}"),
        ("fn work() -> u8 {", "pub(crate) fn work(of: u8) -> u8 {"),
        ("other: u8", "other: Vec<u8>"),
        (
            "fn work()",
            "const MORE: u8 = { 3 };\nimpl Seen { fn new() {} }\nfn work()",
        ),
        ("use std::fmt;", "use std::{fmt::{self}};"),
    ] {
        let now = FILE.replace(was, is);
        assert_eq!(why(&now), None, "{is}");
    }
}

const BASE: &str =
    "use a::{b, c};\nmod one;\n#[derive(Debug)]\nstruct S;\nfn f(a: u8) -> u8 {\n    \
                    a\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn base() \
                    { assert!(f(1) > 0); }\n}\n";

fn change(pairs: &[(&str, &str)]) -> String {
    let mut text = BASE.to_owned();
    for (was, is) in pairs {
        assert!(text.contains(was), "{was}");
        text = text.replace(was, is);
    }
    text
}

fn merged(ours: &str, theirs: &str) -> Result<Expected, String> {
    Expected::merged(&read(BASE), &read(ours), &read(theirs), None)
}

#[test]
fn honest_answers_to_what_two_sides_changed_are_accepted() {
    type Pairs<'a> = &'a [(&'a str, &'a str)];
    const NEW: &str = "    #[test]\n    fn base()";
    let cases: [(&str, Pairs, Pairs, Pairs); 11] = [
        (
            "both changed a function",
            &[("    a\n", "    a + 1\n")],
            &[("    a\n", "    a * 2\n")],
            &[("    a\n", "    a * 2 + 1\n")],
        ),
        (
            "both changed its head",
            &[("f(a: u8)", "f(a: u16)")],
            &[("fn f(a: u8)", "pub fn f(a: u8, b: u8)")],
            &[("fn f(a: u8)", "pub fn f(a: u16, b: u8)")],
        ),
        (
            "each brings in a name",
            &[("{b, c}", "{b, c, d}")],
            &[("{b, c}", "{b, c, e}")],
            &[("{b, c}", "{b, c, d, e}")],
        ),
        (
            "the names are written on lines of their own",
            &[("{b, c}", "{b, c, d}")],
            &[("{b, c}", "{b, c, e}")],
            &[("{b, c};", "{b, c};\nuse a::{d, e};")],
        ),
        (
            "one drops a name that the other keeps",
            &[("{b, c}", "{b}")],
            &[("{b, c}", "{b, c, e}")],
            &[("{b, c}", "{b, e}")],
        ),
        (
            "each adds a module",
            &[("mod one;", "mod one;\nmod two;")],
            &[("mod one;", "mod one;\nmod three;")],
            &[("mod one;", "mod one;\nmod three;\nmod two;")],
        ),
        (
            "each derives something",
            &[("(Debug)", "(Debug, Clone)")],
            &[("(Debug)", "(Debug, Default)")],
            &[("(Debug)", "(Debug, Clone, Default)")],
        ),
        (
            "each adds a test",
            &[(NEW, "    #[test]\n    fn x() { a(); }\n    #[test]\n    fn base()")],
            &[(NEW, "    #[test]\n    fn y() { b(); }\n    #[test]\n    fn base()")],
            &[(
                NEW,
                "    #[test]\n    fn y() { b(); }\n    #[test]\n    fn x() { a(); }\n    #[test]\n    fn base()",
            )],
        ),
        (
            "one changed a test and the other the code",
            &[("> 0", "> 1"), ("    a\n", "    a + 1\n")],
            &[("    a\n", "    a * 2\n")],
            &[("> 0", "> 1"), ("    a\n", "    a * 2 + 1\n")],
        ),
        (
            "one took the code out",
            &[("struct S;", "struct S(u8);")],
            &[("#[derive(Debug)]\nstruct S;\n", "")],
            &[("#[derive(Debug)]\nstruct S;\n", "")],
        ),
        (
            "each calls a macro",
            &[("mod one;", "mod one;\nstart!(1);")],
            &[("mod one;", "mod one;\nstart! { 2 }")],
            &[("mod one;", "mod one;\nstart!(1);\nstart! { 2 }")],
        ),
    ];
    for (case, ours, theirs, answer) in cases {
        let expected = merged(&change(ours), &change(theirs)).unwrap();
        assert_eq!(expected.refuses(&read(&change(answer))), None, "{case}");
    }
}

#[test]
fn what_a_macro_can_tell_apart_is_a_change() {
    let pairs = [
        ("fn a() {}", "/// hidden\nfn a() {}"),
        ("fn a() {}", "/** hidden */ fn a() {}"),
        ("fn a() {}", "//! hidden\nfn a() {}"),
        ("fn a() {}", "/*! hidden */ fn a() {}"),
        ("/// one\nfn a() {}", "/// two\nfn a() {}"),
        ("/// one\nx y", "/// one x\ny"),
        ("\"x\" skip", "\"x\"skip"),
        ("r\"x\" skip", "r\"x\"skip"),
        ("r#\"x\"# skip", "r#\"x\"#skip"),
        ("b\"x\" skip", "b\"x\"skip"),
        ("br\"x\" skip", "br\"x\"skip"),
        ("br#\"x\"# skip", "br#\"x\"#skip"),
        ("c\"x\" skip", "c\"x\"skip"),
        ("cr#\"x\"# skip", "cr#\"x\"#skip"),
        ("'x' skip", "'x'skip"),
        ("'\\n' skip", "'\\n'skip"),
        ("b'x' skip", "b'x'skip"),
        ("1 skip", "1skip"),
        ("1.5 skip", "1.5skip"),
        ("1 .", "1."),
        ("1 . .", "1. ."),
        ("1e + _5", "1e+_5"),
        ("1e + 5", "1e+5"),
        ("1_E - 5", "1_E-5"),
        ("1.5e - 3f64", "1.5e-3f64"),
        ("0b1e + 2", "0b1e+2"),
        ("0o1_e + 2", "0o1_e+2"),
        ("x", "r#x"),
        ("z \"x\"", "z\"x\""),
        ("z 'x'", "z'x'"),
        ("z 'x", "z'x"),
        ("z #x", "z#x"),
        ("'r #x", "'r#x"),
        ("# \"x\"", "#\"x\""),
        ("# #", "##"),
        ("< <", "<<"),
        ("= >", "=>"),
        ("'x y", "'xy"),
    ];
    let missed: Vec<_> = pairs
        .into_iter()
        .filter(|(one, other)| {
            let places = [
                ("tests_for!{", "\n}"),
                ("macro_rules! m { () => {", "\n}; }"),
                ("fn f() { macro_rules! m { () => {", "\n}; } }"),
                ("#[test] fn f() { m!{", "\n} }"),
                ("fn f() { #[cfg(test)] m!{", "\n} }"),
            ];
            places.iter().any(|(open, close)| {
                let of = |text: &str| read(&format!("{open}{text}{close}"));
                of(one).expected().refuses(&of(other)).is_none()
                    || of(other).expected().refuses(&of(one)).is_none()
            })
        })
        .collect();
    assert!(missed.is_empty(), "{missed:#?}");
    for (one, other) in [
        ("a b", "a /* x */ b"),
        ("a b", "a //// x\n b"),
        ("a b", "a /*** x */ b"),
        ("a b", "a /**/ b"),
        ("/// one\na b", "/// one\n\n  a // two\n b"),
        ("f(1,2)", "f( 1, 2 )"),
        ("1usize+2", "1usize + 2"),
        ("1_usize-2", "1_usize - 2"),
        ("0x1e+2", "0x1e + 2"),
        ("0xE-2", "0xE - 2"),
        ("0b1usize+2", "0b1usize + 2"),
        ("0o7usize+2", "0o7usize + 2"),
        ("1e5+2", "1e5 + 2"),
    ] {
        let of = |text: &str| read(&format!("tests_for!{{{text}\n}}"));
        assert_eq!(of(one).expected().refuses(&of(other)), None, "{other}");
    }
}

#[test]
fn a_doc_comment_is_free_on_plain_code_and_kept_on_a_test() {
    const DOCS: &str = "//! file\n/// module\npub mod a;\n/// name\npub use b::c;\n\
                        /// macro\n#[macro_export]\nmacro_rules! m { () => {}; }\n\
                        /// call\nm!();\n/// type\nstruct S {\n    /// field\n    a: u8,\n}\n\
                        /// function\nfn f() {\n    //! body\n}\n\
                        #[test]\n/// test\nfn t() {}\n#[odd]\n/// odd\nmod o {}\n\
                        #[cfg(test)]\nmod tests {\n    //! inner\n}\n";
    let was = read(DOCS).expected();
    for free in [
        "file", "module", "name", "macro", "call", "type", "field", "function", "body",
    ] {
        let doc = [format!("/// {free}\n"), format!("//! {free}\n")];
        let doc = doc.iter().find(|doc| DOCS.contains(*doc)).unwrap();
        for now in [doc.replace(free, "other"), String::new()] {
            let now = DOCS.replace(doc, &now);
            assert_ne!(now, DOCS);
            assert_eq!(was.refuses(&read(&now)), None, "{free}");
        }
    }
    for kept in ["/// test", "/// odd", "//! inner"] {
        let now = DOCS.replace(kept, &format!("{kept} other"));
        assert_ne!(now, DOCS);
        assert!(was.refuses(&read(&now)).is_some(), "{kept}");
    }
}

#[test]
fn a_test_that_one_side_deleted_stays_deleted() {
    let base = BASE.replace(
        "    #[test]\n",
        "    #[test]\n    fn old() {}\n    #[test]\n",
    );
    let changed = base.replace("    a\n", "    a * 2\n");
    let answer = BASE.replace("    a\n", "    a * 2\n");
    let none_left = answer.replace("    #[test]\n", "");
    for (ours, theirs) in [(BASE, changed.as_str()), (changed.as_str(), BASE)] {
        let (base, ours, theirs) = (read(&base), read(ours), read(theirs));
        let expected = Expected::merged(&base, &ours, &theirs, None).unwrap();
        assert_eq!(expected.refuses(&read(&answer)), None);
        for wrong in [&changed, &none_left] {
            assert!(expected.refuses(&read(wrong)).is_some(), "{wrong}");
        }
    }
}

#[test]
fn a_file_made_to_exhaust_the_queue_is_refused_soon() {
    const MANY: usize = 100_000;
    let nested = |open: &str, close: &str| {
        let (open, close) = (open.repeat(MANY), close.repeat(MANY));
        move |before: &str, after: &str| format!("{before}{open}{close}{after}")
    };
    let long = "a".repeat(MANY);
    let given = nested("cfg_attr(all(),", ")");
    let files = [
        ("a nested condition", given("#[", "] fn a() {}")),
        ("the same in a module", given("mod a { #[", "] fn a() {} }")),
        ("the same in a function", given("fn a() { #[", "] b(); }")),
        ("nested modules", nested("mod a {", "}")("", "")),
        ("nested names", nested("a::{", "}")("use ", ";")),
        ("nested attributes", nested("#[a ", "]")("fn a() {", "}")),
        ("nested calls", nested("cfg!(", ")")("fn a() {", "}")),
        ("nested blocks", nested("{", "}")("fn a() ", "")),
        (
            "attributes in a row",
            format!("fn a() {{ {} b(); }}", "#[cfg(test)] ".repeat(MANY)),
        ),
        (
            "a long name over many items",
            format!("mod {long} {{ {} }}", "fn a() {} ".repeat(MANY)),
        ),
        (
            "a long head over many attributes",
            format!("impl {long} {{ {} }}", "#[a] b!(); ".repeat(MANY)),
        ),
        (
            "a long path over many names",
            format!("use {long}::{{{}}};", "b::{},".repeat(MANY)),
        ),
        ("a very long file", "fn a() {}\n".repeat(10 * MANY)),
    ];
    for (trick, text) in files {
        let begun = std::time::Instant::now();
        assert!(Parts::of(&text, false).is_err(), "{trick}");
        let took = begun.elapsed();
        assert!(took.as_secs() < 5, "{trick}: {took:?}");
    }
    let tests = (0..50_000).map(|n| format!("#[test]\nfn a{n}() {{ b({n}); }}\n"));
    let long = read(&tests.collect::<String>());
    let begun = std::time::Instant::now();
    let expected = Expected::merged(&long, &long, &long, None).unwrap();
    assert_eq!(expected.refuses(&long), None);
    assert!(begun.elapsed().as_secs() < 20);
}

#[test]
fn what_both_sides_changed_is_judged_only_when_git_settles_it() {
    let (ours, theirs) = (change(&[("> 0", "> 1")]), change(&[("f(1)", "f(2)")]));
    let name = merged(&ours, &theirs).unwrap_err();
    assert_eq!(name, "fn base in mod tests");
    let both = read(&change(&[("f(1) > 0", "f(2) > 1")]));
    let by_git = [both.clone(), both.clone()];
    let sides = [BASE, &ours, &theirs].map(read);
    let merged_by = |git: &[Parts; 2]| Expected::merged(&sides[0], &sides[1], &sides[2], Some(git));
    assert_eq!(merged_by(&by_git).unwrap().refuses(&both), None);
    assert!(merged_by(&by_git).unwrap().refuses(&sides[1]).is_some());
    assert!(merged_by(&[both, read(&ours)]).is_err());

    let call = |with: &str| format!("made!({with});\n{BASE}");
    let (base, ours, theirs) = (read(&call("1")), read(&call("1, 2")), read(&call("1, 3")));
    let name = Expected::merged(&base, &ours, &theirs, None).unwrap_err();
    assert_eq!(name, "the made! calls in the file");
}

#[test]
fn a_changed_order_and_a_lost_half_are_refused() {
    let was = read("macro_rules! a { () => {} }\na!();\nmod x;\nfn f() {}");
    let now = read("mod x;\na!();\nmacro_rules! a { () => {} }");
    let why = was.expected().refuses(&now).unwrap();
    assert!(why.contains("order"), "{why}");

    let (ours, theirs) = (change(&[("mod one;", "mod one;\nmod two;")]), change(&[]));
    let expected = merged(&ours, &theirs).unwrap();
    let why = expected.refuses(&read(BASE)).unwrap();
    assert!(why.contains("mod two;"), "{why}");
}

#[test]
fn a_file_for_tests_alone_is_kept_whole_and_modules_say_what_takes_them_in() {
    let text = "fn helper() -> u8 { 1 }\n";
    let parts = Parts::of(text, true).unwrap();
    let now = Parts::of("fn helper() -> u8 { 2 }\n", true).unwrap();
    assert!(parts.expected().refuses(&now).is_some());
    assert_eq!(read(FILE).takes_module("more"), Some(true));
    assert_eq!(read(FILE).takes_module("checks"), Some(false));
    assert_eq!(read(FILE).takes_module("plain"), None);
}

#[test]
fn every_rust_file_of_this_project_can_be_read() {
    let home = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut folders = vec![home.join("../../src"), home.join("../../crates")];
    let mut read = 0;
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                let parts = Parts::of(&text, false);
                let parts = parts.unwrap_or_else(|why| panic!("{}: {why}", path.display()));
                assert_eq!(parts.expected().refuses(&parts), None, "{}", path.display());
                read += 1;
            }
        }
    }
    assert!(read > 50);
}
