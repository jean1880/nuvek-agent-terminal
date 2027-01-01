const READABLE_CHARS: usize = 400;

/// Why a check did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trouble {
    Mismatch(String),
    Unchecked(String),
}

/// How a whole run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Fits,
    Mismatch,
    Unchecked,
}

impl Verdict {
    /// Returns the process exit status that stands for this verdict.
    pub fn exit_code(self) -> u8 {
        match self {
            Verdict::Fits => 0,
            Verdict::Mismatch => 1,
            Verdict::Unchecked => 2,
        }
    }
}

/// What one release passed, failed and could not be asked.
#[derive(Debug, Default)]
pub struct Report {
    pub passed: Vec<String>,
    pub troubles: Vec<Trouble>,
    pub outside: Vec<String>,
    pub raised: usize,
}

impl Report {
    pub fn pass(&mut self, what: impl Into<String>) {
        self.passed.push(what.into());
    }

    pub fn mismatch(&mut self, what: impl Into<String>) {
        self.trouble(Trouble::Mismatch(what.into()));
    }

    /// Counts a trouble and lists it once, however many starts showed it.
    pub fn trouble(&mut self, trouble: Trouble) {
        self.raised += 1;
        if !self.troubles.contains(&trouble) {
            self.troubles.push(trouble);
        }
    }

    /// Returns the verdict: a mismatch outweighs a check that could not run.
    pub fn verdict(&self) -> Verdict {
        if self
            .troubles
            .iter()
            .any(|t| matches!(t, Trouble::Mismatch(_)))
        {
            Verdict::Mismatch
        } else if self.troubles.is_empty() && !self.passed.is_empty() {
            Verdict::Fits
        } else {
            Verdict::Unchecked
        }
    }

    /// Returns the report's lines, each naming the release it is about.
    pub fn lines(&self, release: &str) -> Vec<String> {
        let passed = self.passed.iter().map(|p| format!("pass: {p}"));
        let troubles = self.troubles.iter().map(|t| match t {
            Trouble::Mismatch(what) => format!("MISMATCH in {release}: {what}"),
            Trouble::Unchecked(what) => format!("NOT CHECKED in {release}: {what}"),
        });
        let outside = self.outside.iter().map(|o| format!("out of reach: {o}"));
        passed.chain(troubles).chain(outside).collect()
    }
}

/// Returns a program's own words as one short line without control characters.
pub fn readable(text: &str) -> String {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    let line = words.join(" ");
    match line.char_indices().nth(READABLE_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}
