//! Splits an agent's output into lines without ever holding more than a cap: a line past it is
//! dropped up to its newline and reported once.

/// The longest line an agent's output may hold. The largest honest frame carries a whole file a
/// tool read as base64, a third larger than the file, and Claude repeats it in the frame's
/// `tool_use_result`: a PDF of some tens of megabytes comes to about a hundred. (Codex resumes
/// with `excludeTurns`, so its replies carry no history.)
pub const MAX_AGENT_LINE_BYTES: usize = 128 << 20;

/// One thing [`LineSplitter::next_line`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// A line without its newline.
    Text(Vec<u8>),
    /// A line went over the cap; the rest of it is skipped.
    TooLong,
}

/// The unfinished line between two reads.
#[derive(Debug)]
pub struct LineSplitter {
    partial: Vec<u8>,
    max: usize,
    skipping: bool,
}

impl LineSplitter {
    pub fn new(max: usize) -> Self {
        Self {
            partial: Vec::new(),
            max,
            skipping: false,
        }
    }

    /// Takes bytes off the front of `chunk` up to the next thing to report; `None` once the
    /// chunk is used up.
    pub fn next_line(&mut self, chunk: &mut &[u8]) -> Option<Line> {
        while !chunk.is_empty() {
            let newline = chunk.iter().position(|b| *b == b'\n');
            let (part, rest) = chunk.split_at(newline.unwrap_or(chunk.len()));
            *chunk = rest.get(1..).unwrap_or_default();
            if self.skipping {
                self.skipping = newline.is_none();
                continue;
            }
            if part.len() > self.max - self.partial.len() {
                self.partial = Vec::new();
                self.skipping = newline.is_none();
                return Some(Line::TooLong);
            }
            self.partial.extend_from_slice(part);
            if newline.is_some() {
                return Some(Line::Text(std::mem::take(&mut self.partial)));
            }
        }
        None
    }

    /// The last line, when the output ended without a newline.
    pub fn finish(&mut self) -> Option<Vec<u8>> {
        Some(std::mem::take(&mut self.partial)).filter(|p| !p.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(max: usize, chunks: &[&str]) -> Vec<Line> {
        let mut splitter = LineSplitter::new(max);
        let mut out = Vec::new();
        for chunk in chunks {
            let mut bytes = chunk.as_bytes();
            while let Some(line) = splitter.next_line(&mut bytes) {
                out.push(line);
            }
        }
        out.extend(splitter.finish().map(Line::Text));
        out
    }

    fn text(s: &str) -> Line {
        Line::Text(s.as_bytes().to_vec())
    }

    #[test]
    fn lines_cross_chunks_and_a_long_one_is_reported_once_and_skipped() {
        assert_eq!(
            split(4, &["ab", "cd\n\nef", "\ng"]),
            [text("abcd"), text(""), text("ef"), text("g")]
        );
        assert_eq!(
            split(4, &["abc", "de", "fghij", "k\nok\n"]),
            [Line::TooLong, text("ok")]
        );
        assert_eq!(split(4, &["abcde\nok"]), [Line::TooLong, text("ok")]);
    }
}
