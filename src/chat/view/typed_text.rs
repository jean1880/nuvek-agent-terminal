use std::ops::Range;

/// Which characters of the message box the user typed at the keyboard.
#[derive(Debug, Default, Clone)]
pub struct TypedText {
    typed: Vec<bool>,
    last: Option<Range<usize>>,
}

/// Returns where the first word of a text starts when it is an exclamation mark.
fn mark_at(text: &str) -> Option<usize> {
    let at = text.chars().position(|c| !c.is_whitespace())?;
    (text.chars().nth(at) == Some('!')).then_some(at)
}

impl TypedText {
    /// Takes in characters nobody is known to have typed.
    pub fn insert(&mut self, at: usize, count: usize) {
        let at = at.min(self.typed.len());
        self.typed.splice(at..at, std::iter::repeat_n(false, count));
        self.last = Some(at..at + count);
    }

    pub fn delete(&mut self, range: Range<usize>) {
        let end = range.end.min(self.typed.len());
        self.typed.drain(range.start.min(end)..end);
        self.last = None;
    }

    /// Notes that the last insertion was typed, when it has as many characters as the typed text.
    pub fn commit(&mut self, count: usize) {
        let last = self.last.take().filter(|last| last.len() == count);
        if let Some(typed) = last.and_then(|last| self.typed.get_mut(last)) {
            typed.fill(true);
        }
    }

    /// Takes back what was typed, as for a text the app put something into.
    pub fn forget(&mut self) {
        self.typed.fill(false);
        self.last = None;
    }

    /// Returns whether the user typed the exclamation mark `text` starts with and what follows it.
    pub fn starts_shell_line(&self, text: &str) -> bool {
        if text.chars().count() != self.typed.len() {
            return false;
        }
        mark_at(text).is_some_and(|at| {
            self.typed.get(at) == Some(&true) && self.typed.get(at + 1) != Some(&false)
        })
    }

    /// Gives the start of a text that was put back its permission again.
    pub fn restore_start(&mut self, text: &str) {
        if let Some(at) = mark_at(text) {
            self.typed
                .iter_mut()
                .skip(at)
                .take(2)
                .for_each(|t| *t = true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_at(typed: &mut TypedText, at: usize, text: &str) {
        let count = text.chars().count();
        typed.insert(at, count);
        typed.commit(count);
    }

    #[test]
    fn only_a_typed_mark_and_space_start_a_shell_line() {
        let mut typed = TypedText::default();
        type_at(&mut typed, 0, " é!");
        assert!(!typed.starts_shell_line(" é!"));
        typed.delete(1..2);
        assert!(typed.starts_shell_line(" !"));
        typed.insert(2, 1);
        assert!(!typed.starts_shell_line(" ! "), "a pasted space");
        typed.delete(2..3);
        type_at(&mut typed, 2, " ");
        typed.insert(3, 2);
        assert!(typed.starts_shell_line(" ! ls"), "a pasted rest");
        typed.forget();
        assert!(!typed.starts_shell_line(" ! ls"));
        typed.restore_start(" ! ls");
        assert!(typed.starts_shell_line(" ! ls"));
        assert!(!typed.starts_shell_line(" ! l"), "another text");
    }

    #[test]
    fn a_commit_counts_only_for_the_insertion_it_made() {
        let mut typed = TypedText::default();
        typed.insert(0, 4);
        typed.commit(1);
        typed.commit(4);
        assert!(!typed.starts_shell_line("! ls"));
        typed.insert(0, 2);
        typed.delete(2..6);
        typed.commit(2);
        assert!(!typed.starts_shell_line("! "));
    }
}
