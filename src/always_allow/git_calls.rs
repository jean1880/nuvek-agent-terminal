use std::path::{Path, PathBuf};

use super::git_settings::{Proof, Unproved, UNKNOWN_CALL};

const GLOBAL_FLAGS: &[&str] = &[
    "-P",
    "--no-pager",
    "--no-optional-locks",
    "--no-lazy-fetch",
    "--no-advice",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
];

const TRANSFERS: &[&str] = &["fetch", "pull", "push"];

const FORMATS: &[&str] = &["--format", "--pretty", "--sort", "--group"];

const DIFF: &str = "-p -u --patch -s --no-patch -U? --unified? -W --function-context --raw \
    --patch-with-stat --stat? --numstat --shortstat --dirstat? --summary --compact-summary \
    --name-only --name-status --check --binary --full-index --color? --no-color --abbrev? \
    --no-abbrev -z -M? --find-renames? -C? --find-copies? --find-copies-harder -D -R -a --text \
    --no-renames -w -b --ignore-all-space --ignore-space-change --ignore-space-at-eol \
    --ignore-cr-at-eol --ignore-blank-lines --minimal --patience --histogram --diff-algorithm= \
    --word-diff? --word-diff-regex= --color-words? --color-moved? --no-color-moved --relative? \
    --no-relative --no-prefix --src-prefix= --dst-prefix= --inter-hunk-context= --exit-code \
    --quiet --no-ext-diff --no-textconv --ignore-submodules? -S= -G= --pickaxe-all \
    --pickaxe-regex --diff-filter=";

const REVISIONS: &str = "-# -n= --max-count= --skip= --since= --after= --until= --before= \
    --author= --committer= --grep= --all-match --invert-grep -i --regexp-ignore-case -E \
    --extended-regexp -F --fixed-strings --perl-regexp --merges --no-merges --first-parent \
    --all --branches? --tags? --remotes? --exclude= --not --reverse --date-order --topo-order \
    --author-date-order --ancestry-path? --left-right --left-only --right-only --cherry-pick \
    --cherry-mark --cherry --boundary --simplify-by-decoration --full-history --parents \
    --children --abbrev-commit --no-abbrev-commit --abbrev? --oneline --format? --pretty? --date=";

const LOG: &str = "--graph --no-graph --decorate? --no-decorate --decorate-refs= --source \
    --follow --cc -c -m --no-notes --use-mailmap --no-mailmap -L= -q -t -r --root";

const TRANSFER: &str = "-v --verbose -q --quiet --progress --no-progress --all --tags \
    --prune --dry-run -f --force --set-upstream --no-recurse-submodules";

const FETCH: &str = "-p -t --no-tags --depth= --deepen= --unshallow --shallow-since=";

const DESTROYS: &[(&str, &[&str])] = &[
    ("reflog", &["expire", "delete", "drop", "write"]),
    (
        "stash",
        &[
            "clear", "drop", "branch", "create", "store", "save", "export", "import",
        ],
    ),
];

const TABLE: &[(&str, &[&str])] = &[
    (
        "status",
        &[
            "-s --short -b --branch -sb --porcelain? --long -z --null -v -vv --verbose",
            "-u? --untracked-files? --ignored? --ignore-submodules? --show-stash --ahead-behind",
            "--no-ahead-behind --column? --no-column --renames --no-renames --find-renames?",
        ],
    ),
    ("diff", &["--cached --staged --merge-base", DIFF]),
    ("log", &[LOG, REVISIONS, DIFF]),
    ("show", &[LOG, REVISIONS, DIFF]),
    ("reflog", &[LOG, REVISIONS, DIFF]),
    ("stash list", &[LOG, REVISIONS, DIFF]),
    (
        "stash show",
        &["-u --include-untracked --only-untracked", DIFF],
    ),
    (
        "blame",
        &[
            "-w -L= -M? -C? -s -e --show-email -f --show-name -n --show-number -l -t -c -b --root",
            "-p --porcelain --line-porcelain --incremental --abbrev? --date= --since=",
            "--ignore-rev= --ignore-revs-file= --first-parent",
        ],
    ),
    (
        "branch",
        &[
            "-a --all -r --remotes -v -vv --verbose -av -avv -l --list --show-current",
            "-d -D --delete -m -M --move -c -C --copy -f --force -u= --set-upstream-to=",
            "--unset-upstream -t --track? --no-track --contains? --no-contains? --merged?",
            "--no-merged? --points-at= --sort= --format= --color? --no-color --column?",
            "--no-column -q --quiet -i --ignore-case --abbrev? --no-abbrev",
        ],
    ),
    (
        "describe",
        &[
            "--tags --all --always --long --abbrev? --dirty? --broken? --match= --exclude=",
            "--contains --exact-match --first-parent --candidates=",
        ],
    ),
    (
        "rev-parse",
        &[
            "--show-toplevel --git-dir --absolute-git-dir --git-common-dir --git-path",
            "--show-prefix --show-cdup --is-inside-work-tree --is-inside-git-dir",
            "--is-bare-repository --is-shallow-repository --abbrev-ref? --short? --verify -q",
            "--quiet --symbolic --symbolic-full-name --all --branches? --tags? --remotes?",
            "--path-format? --show-object-format?",
        ],
    ),
    (
        "rev-list",
        &[
            "--count --objects --quiet --max-parents? --min-parents?",
            REVISIONS,
        ],
    ),
    (
        "ls-files",
        &[
            "-z -t -v -c --cached -d --deleted -m --modified -o --others -co -i --ignored -s",
            "--stage -k --killed -u --unmerged -x= --exclude= --exclude-standard --full-name",
            "--error-unmatch --abbrev? --directory --no-empty-directory --eol --deduplicate",
            "--format=",
        ],
    ),
    (
        "ls-tree",
        &[
            "-r -t -d -l -z --long --name-only --name-status --object-only --full-name",
            "--full-tree --abbrev? --format=",
        ],
    ),
    ("cat-file", &["-p -t -s -e"]),
    (
        "show-ref",
        &[
            "--head --heads --tags --verify --exists -q --quiet -d --dereference -s --hash?",
            "--abbrev?",
        ],
    ),
    (
        "merge-base",
        &["-a --all --octopus --independent --is-ancestor --fork-point"],
    ),
    (
        "shortlog",
        &[
            "-s -n -e -c -sn -sne -ns -nse --summary --numbered --email --committer --group=",
            "-# --since= --after= --until= --before= --author= --no-merges --merges --all",
            "--branches? --tags? --remotes? --first-parent --format?",
        ],
    ),
    (
        "tag",
        &[
            "-l --list -n? -d --delete -a --annotate -m= -am= --message= -F= --file= -f --force",
            "--sort= --format= --contains? --no-contains? --merged? --no-merged? --points-at=",
            "--column? --no-column --color? -i --ignore-case",
        ],
    ),
    (
        "add",
        &[
            "-A --all -u --update -n --dry-run -v --verbose -f --force -N --intent-to-add",
            "--ignore-errors --refresh --renormalize --chmod= --sparse",
        ],
    ),
    (
        "commit",
        &[
            "-m= --message= -am= -qm= -aqm= -sm= -asm= -a --all -F= --file= --amend --no-edit",
            "--allow-empty --allow-empty-message -q --quiet -v --verbose -s --signoff",
            "--no-signoff --author= --date= -C= --reuse-message= --fixup= --squash=",
            "--reset-author --trailer= --cleanup= --no-gpg-sign --dry-run --short --porcelain",
            "-o --only -i --include --status --no-status -u? --untracked-files?",
        ],
    ),
    (
        "restore",
        &[
            "-s= --source= -S --staged -W --worktree -SW -q --quiet --progress --no-progress",
            "--ours --theirs --ignore-unmerged --overlay --no-overlay",
        ],
    ),
    (
        "switch",
        &[
            "-c= --create= -C= --force-create= -d --detach --orphan= -t --track? --no-track",
            "--guess --no-guess -q --quiet -f --force --discard-changes -m --merge --progress",
            "--no-progress",
        ],
    ),
    (
        "checkout",
        &[
            "-b= -B= -d --detach --orphan= -t --track? --no-track --guess --no-guess -q --quiet",
            "-f --force -m --merge --ours --theirs --overlay --no-overlay --progress",
            "--no-progress",
        ],
    ),
    (
        "stash",
        &[
            "-u --include-untracked -a --all -k --keep-index --no-keep-index -S --staged",
            "-q --quiet -m= -um= --message=",
        ],
    ),
    ("stash pop", &["--index -q --quiet"]),
    ("stash apply", &["--index -q --quiet"]),
    ("mv", &["-f --force -n --dry-run -v --verbose -k"]),
    (
        "rm",
        &["-r -f --force -rf -fr --cached -n --dry-run -q --quiet --ignore-unmatch --sparse"],
    ),
    (
        "reset",
        &["--soft --mixed --hard --merge --keep -q --quiet -N --intent-to-add"],
    ),
    ("worktree list", &["--porcelain -v --verbose -z"]),
    ("remote", &["-v --verbose"]),
    (
        "fetch",
        &[
            "-n -P --prune-tags -j= --jobs= --porcelain --atomic",
            FETCH,
            TRANSFER,
        ],
    ),
    (
        "pull",
        &[
            "-r --rebase --rebase=true --rebase=false --rebase=merges --no-rebase --ff --no-ff --ff-only --autostash --no-autostash --stat",
            "--no-stat --squash --no-squash --commit --no-commit --no-edit",
            FETCH,
            TRANSFER,
        ],
    ),
    (
        "push",
        &[
            "-u -n -d --delete --force-with-lease? --no-force-with-lease --force-if-includes",
            "--follow-tags --no-follow-tags --porcelain --atomic -o= --push-option=",
            TRANSFER,
        ],
    ),
];

/// A `git` call read whole: every option in it is in the table.
pub(super) struct Call<'a> {
    pub dir: PathBuf,
    pub sub: &'a str,
    pub remote: Option<&'a str>,
}

impl<'a> Call<'a> {
    /// Reads the call `argv` makes in `cwd`, or refuses it.
    pub fn read(argv: &'a [String], cwd: &Path) -> Proof<Self> {
        let unknown = Unproved(UNKNOWN_CALL);
        let mut dir = cwd.to_owned();
        let mut words = argv.iter().skip(1).map(String::as_str);
        let sub = loop {
            match words.next().ok_or(unknown)? {
                "-C" => dir.push(words.next().ok_or(unknown)?),
                word if GLOBAL_FLAGS.contains(&word) => {}
                word => break word,
            }
        };
        let args: Vec<&str> = words.collect();
        let listed = |name: &str| TABLE.iter().find(|(n, _)| *n == name).map(|(_, o)| *o);
        let action = args.first().and_then(|a| listed(&format!("{sub} {a}")));
        let shown = sub == "stash" && matches!(args.first(), Some(&("list" | "show")));
        let (options, args) = match action {
            Some(options) => (options, &args[1..]),
            None => (listed(sub).ok_or(unknown)?, &args[..]),
        };
        let destroys = DESTROYS.iter().find(|(name, _)| *name == sub);
        if destroys.is_some_and(|(_, words)| args.iter().any(|a| words.contains(a))) {
            return Err(unknown);
        }
        let plain = plain_words(options, args).ok_or(unknown)?;
        if sub == "remote" && !plain.is_empty() {
            return Err(unknown);
        }
        Ok(Self {
            dir,
            sub: if shown { "log" } else { sub },
            remote: plain.first().copied(),
        })
    }

    /// Whether the call exchanges commits with a remote.
    pub fn transfers(&self) -> bool {
        TRANSFERS.contains(&self.sub)
    }
}

/// Whether git may take `word` for an option.
fn dashed(word: &str) -> bool {
    word.len() > 1 && word.starts_with('-')
}

/// Returns the words that are neither options nor their values, or `None` for an unknown option.
fn plain_words<'a>(options: &[&str], args: &[&'a str]) -> Option<Vec<&'a str>> {
    let mut plain = Vec::new();
    let mut ended = false;
    let formats = |word: &str| FORMATS.iter().any(|f| word.starts_with(f));
    let signed = |pair: &[&str]| formats(pair[0]) && pair.iter().any(|word| verifies(word));
    if args.windows(2).any(signed) || args.last().is_some_and(|last| signed(&[*last])) {
        return None;
    }
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        if !dashed(word) {
            plain.push(word);
        } else if ended {
            return None;
        } else if word == "--" {
            ended = true;
        } else {
            if takes_next(options, word)? {
                words
                    .next()
                    .filter(|value| !dashed(value) || value.starts_with("- "))?;
            }
        }
    }
    Some(plain)
}

/// Whether the option `word` takes the next word as its value, or `None` when it is not listed.
fn takes_next(options: &[&str], word: &str) -> Option<bool> {
    let number = word[1..].bytes().all(|b| b.is_ascii_digit());
    for listed in options.iter().flat_map(|group| group.split_whitespace()) {
        let name = listed.trim_end_matches(['=', '?']);
        let valued = name != listed;
        match word.strip_prefix(name) {
            Some("") => return Some(listed.ends_with('=')),
            Some(rest) if valued && (rest.starts_with('=') || !name.starts_with("--")) => {
                return Some(false);
            }
            None if listed == "-#" && number => return Some(false),
            _ => {}
        }
    }
    None
}

/// Whether a format or sort key has git start a signature checker.
fn verifies(text: &str) -> bool {
    text.contains("signature") || (text.contains('%') && text.contains('G'))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    pub const DAILY: &[&str] = &[
        "status",
        "status --short --branch",
        "status -sb",
        "status -uno",
        "status --porcelain=v2",
        "diff",
        "diff --cached --stat",
        "diff HEAD^ -- src/a.rs",
        "diff --name-only main...HEAD",
        "diff -U3 --no-color",
        "log --oneline -5",
        "log --oneline --graph --all -n 20",
        "log --format='%h %an %s' --since='2 days ago'",
        "log -p --follow -- a.txt",
        "log -S needle --author me",
        "show --stat HEAD",
        "show HEAD:a.txt",
        "blame -L 1,5 a.txt",
        "branch -vv",
        "branch --show-current",
        "branch --contains HEAD",
        "branch -D topic",
        "describe --tags --always --dirty",
        "rev-parse --show-toplevel",
        "rev-parse --abbrev-ref HEAD",
        "rev-parse --short=8 HEAD",
        "rev-list --count HEAD",
        "ls-files --others --exclude-standard",
        "ls-tree -r --name-only HEAD",
        "cat-file -p HEAD",
        "show-ref --tags",
        "merge-base main HEAD",
        "merge-base --is-ancestor main HEAD",
        "shortlog -sn HEAD",
        "reflog -10",
        "tag -l 'v*'",
        "tag -a v1 -m 'first one'",
        "add -A",
        "add -- a.txt",
        "commit -m 'a message'",
        "commit -am 'a message'",
        "commit --amend --no-edit",
        "commit -F -",
        "restore --staged a.txt",
        "restore --source=HEAD^ a.txt",
        "switch -c topic",
        "switch -",
        "checkout -b topic origin/main",
        "checkout -- a.txt",
        "stash",
        "stash push -u -m 'a note' -- a.txt",
        "stash list",
        "stash show -p",
        "stash pop",
        "mv a.txt b.txt",
        "rm --cached a.txt",
        "reset --hard HEAD^",
        "reset -q HEAD a.txt",
        "worktree list --porcelain",
        "remote",
        "remote -v",
    ];

    /// Returns the first plain word of a `git` call, or `None` when the call is refused.
    fn remote(args: &str) -> Option<Option<String>> {
        let argv = super::super::command_tokens(&format!("git {args}"))?;
        let call = Call::read(&argv, Path::new("/")).ok()?;
        Some(call.remote.map(str::to_owned))
    }

    /// The commands people use every day are read whole.
    #[test]
    fn daily_calls_are_read() {
        let refused: Vec<_> = DAILY.iter().filter(|c| remote(c).is_none()).collect();
        assert!(refused.is_empty(), "{refused:?}");
    }

    /// An option's value is never taken for the remote, in any form it is written.
    #[test]
    fn a_value_is_never_taken_for_the_remote() {
        for (args, found) in [
            ("push", None),
            ("push -u origin main", Some("origin")),
            ("push -o ci.skip origin", Some("origin")),
            ("push -oci.skip origin", Some("origin")),
            ("push --push-option=ci.skip origin", Some("origin")),
            ("push --force-with-lease=main origin", Some("origin")),
            ("push --force-with-lease origin main", Some("origin")),
            ("push -- origin", Some("origin")),
            ("fetch --depth 1", None),
            ("fetch --depth=1 origin", Some("origin")),
            ("fetch -j 4 --all --prune", None),
            ("fetch -j4 origin", Some("origin")),
            ("pull --rebase origin main", Some("origin")),
            ("pull --ff-only", None),
        ] {
            assert_eq!(remote(args), Some(found.map(str::to_owned)), "{args}");
        }
        for args in [
            "push -o --exec=x origin",
            "push -o",
            "push --force-with",
            "push -uf origin",
        ] {
            assert_eq!(remote(args), None, "{args}");
        }
    }

    /// The installed git knows every listed option and takes each value as the table says.
    #[test]
    fn git_takes_every_listed_option() {
        let tmp = tempfile::tempdir().expect("tmp");
        let run = |words: &[&str]| {
            let out = Command::new("git")
                .args(words)
                .current_dir(tmp.path())
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", tmp.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_EDITOR", "true")
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .output();
            out.map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
        };
        if run(&["init", "-q"]).is_err() {
            return;
        }
        for name in ["user.name", "user.email"] {
            run(&["config", name, "t@example.com"]).expect("config");
        }
        run(&["commit", "-q", "--allow-empty", "-m", "first"]).expect("commit");
        let refuses = |words: &[&str], option: &str| {
            let said = run(words).expect("git");
            let named = said.contains(option.trim_start_matches('-'));
            named && (said.contains("unknown option") || said.contains("unknown switch"))
                || said.contains(&format!("unrecognized argument: {option}"))
        };
        let mut wrong = Vec::new();
        for (name, options) in TABLE {
            for listed in options.iter().flat_map(|group| group.split_whitespace()) {
                let option = if listed == "-#" { "-1" } else { listed };
                let option = option.trim_end_matches(['=', '?']);
                let mut words: Vec<&str> = name.split(' ').collect();
                words.push(option);
                if listed.ends_with('=') {
                    words.push("--not-an-option");
                    if refuses(&words, "--not-an-option") {
                        wrong.push(format!("{name} {listed}: does not take the next word"));
                    }
                    words.pop();
                    words.push("1");
                }
                let attached = format!("{option}=1");
                let mut other = words.clone();
                other.pop();
                other.push(&attached);
                let either = listed.ends_with('?') && !refuses(&other, option);
                if refuses(&words, option) && !either {
                    wrong.push(format!("{name} {listed}: unknown"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
