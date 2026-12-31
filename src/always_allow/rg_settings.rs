use std::path::Path;

use super::git_settings::{read, Unproved};

const VARIABLE: &str = "RIPGREP_CONFIG_PATH";
const FILE_CAP: u64 = 64 << 10;

const FLAGS: &[&str] = &[
    "auto-hybrid-regex",
    "binary",
    "block-buffered",
    "byte-offset",
    "case-sensitive",
    "column",
    "count",
    "count-matches",
    "crlf",
    "files-with-matches",
    "files-without-match",
    "fixed-strings",
    "follow",
    "heading",
    "hidden",
    "ignore-case",
    "ignore-file-case-insensitive",
    "include-zero",
    "invert-match",
    "json",
    "line-buffered",
    "line-number",
    "line-regexp",
    "max-columns-preview",
    "mmap",
    "multiline",
    "multiline-dotall",
    "no-binary",
    "no-column",
    "no-crlf",
    "no-filename",
    "no-fixed-strings",
    "no-follow",
    "no-heading",
    "no-hidden",
    "no-ignore",
    "no-ignore-dot",
    "no-ignore-exclude",
    "no-ignore-files",
    "no-ignore-global",
    "no-ignore-messages",
    "no-ignore-parent",
    "no-ignore-vcs",
    "no-line-number",
    "no-max-columns-preview",
    "no-messages",
    "no-mmap",
    "no-multiline",
    "no-pcre2",
    "no-pre",
    "no-require-git",
    "no-search-zip",
    "no-text",
    "no-trim",
    "no-unicode",
    "null",
    "null-data",
    "one-file-system",
    "only-matching",
    "pcre2",
    "pretty",
    "quiet",
    "smart-case",
    "stats",
    "stop-on-nonmatch",
    "text",
    "trim",
    "unrestricted",
    "vimgrep",
    "with-filename",
    "word-regexp",
];

const VALUES: &[&str] = &[
    "after-context",
    "before-context",
    "color",
    "colors",
    "context",
    "context-separator",
    "dfa-size-limit",
    "encoding",
    "engine",
    "field-context-separator",
    "field-match-separator",
    "glob",
    "iglob",
    "max-columns",
    "max-count",
    "max-depth",
    "max-filesize",
    "path-separator",
    "regex-size-limit",
    "sort",
    "sortr",
    "threads",
    "type",
    "type-add",
    "type-clear",
    "type-not",
];

const SHORT_FLAGS: &str = ".0abcFHiIlLnNoPpqsSuUvwx";

/// Proves that the settings file ripgrep would read starts no program.
pub(super) fn prove(cwd: Option<&str>, env: &[(String, String)]) -> Result<(), Unproved> {
    for (_, value) in env.iter().filter(|(name, _)| name == VARIABLE) {
        if value.is_empty() {
            continue;
        }
        let cwd = cwd.ok_or(Unproved("no working folder"))?;
        let data = read(&Path::new(cwd).join(value), FILE_CAP)?
            .ok_or(Unproved("a missing ripgrep settings file"))?;
        let text = std::str::from_utf8(&data)
            .map_err(|_| Unproved("an unreadable ripgrep settings file"))?;
        if !harmless(text) {
            return Err(Unproved("a ripgrep setting not known to be harmless"));
        }
    }
    Ok(())
}

/// Whether the settings variable is set, by the environment or in the command itself.
pub(super) fn named(argv: &[String], env: &[(String, String)]) -> bool {
    env.iter().any(|(name, _)| name == VARIABLE) || argv.iter().any(|w| w.contains(VARIABLE))
}

/// Whether every line is an option that only changes what is searched or shown.
fn harmless(text: &str) -> bool {
    let mut lines = text
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    while let Some(line) = lines.next() {
        let ok = if let Some(long) = line.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, _)) => VALUES.contains(&name),
                None if VALUES.contains(&long) => lines.next().is_some(),
                None => FLAGS.contains(&long),
            }
        } else {
            line.strip_prefix('-')
                .is_some_and(|s| !s.is_empty() && s.chars().all(|c| SHORT_FLAGS.contains(c)))
        };
        if !ok {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line that may start a program, or is not known, is never harmless.
    #[test]
    fn only_known_options_are_harmless() {
        for ok in [
            "",
            "# note\n\n--smart-case\n",
            "--max-columns=150\r\n--glob=!.git/*\r\n",
            "--type-add\nweb:*.{html,css}*\n-S",
            "--glob\n--pre=x",
        ] {
            assert!(harmless(ok), "{ok:?}");
        }
        for bad in [
            "--pre=x",
            "--pre\nx",
            "--smart-case\n  --pre=x",
            "--smart-case\n--pre=x",
            "--smart-case=x\n",
            "--hostname-bin=x",
            "--search-zip",
            "-z",
            "-Sz",
            "--made-up",
            "--file=x",
            "--glob",
            "pattern",
            "-",
            "--",
        ] {
            assert!(!harmless(bad), "{bad:?}");
        }
    }
}
