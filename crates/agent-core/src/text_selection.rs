use std::ops::Range;

const THIN_SPACE: char = '\u{2009}';
const SCROLL_PER_PX: f64 = 12.0;
const SCROLL_MIN: f64 = 60.0;
const SCROLL_MAX: f64 = 3000.0;

/// A character position in a conversation: its row, the text in that row, the character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub row: usize,
    pub piece: usize,
    pub offset: usize,
}

/// How a text is written when it is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Prose,
    Verbatim,
    Table,
}

/// A selected text and what separates it from the one before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub gap: &'static str,
    pub kind: Kind,
    pub text: String,
}

/// A box on screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Returns whether `c` is written from right to left or changes the direction.
pub fn turns_text(c: char) -> bool {
    matches!(c, '\u{590}'..='\u{8ff}' | '\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}'
        | '\u{10800}'..='\u{10fff}' | '\u{1e800}'..='\u{1efff}')
}

/// Returns the start and width of each stretch that boxes given by two edges cover.
pub fn stretches(edges: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut boxes: Vec<(i32, i32)> = edges.iter().map(|&(a, b)| (a.min(b), a.max(b))).collect();
    boxes.sort_unstable();
    let mut out: Vec<(i32, i32)> = Vec::new();
    for (start, end) in boxes {
        match out.last_mut() {
            Some((_, reached)) if start <= *reached => *reached = end.max(*reached),
            _ => out.push((start, end)),
        }
    }
    out.iter()
        .map(|&(start, end)| (start, end - start))
        .collect()
}

/// Returns two places in reading order.
pub fn ordered(a: Place, b: Place) -> (Place, Place) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// Returns the characters of a text of `len` characters selected between `from` and `to`.
pub fn span(from: Place, to: Place, row: usize, piece: usize, len: usize) -> Option<Range<usize>> {
    let start = Place {
        row,
        piece,
        offset: 0,
    };
    let end = Place {
        row,
        piece,
        offset: len,
    };
    if from >= end || to <= start {
        return None;
    }
    let at = |place: Place, otherwise: usize| {
        if (place.row, place.piece) == (row, piece) {
            place.offset.min(len)
        } else {
            otherwise
        }
    };
    let range = at(from, 0)..at(to, len);
    (!range.is_empty()).then_some(range)
}

/// Returns the byte index of character `chars` of `text`, or its length past the end.
pub fn byte_at(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at)
}

/// Returns how many characters of `text` start before byte `byte`.
pub fn char_at(text: &str, byte: usize) -> usize {
    text.char_indices().take_while(|(at, _)| *at < byte).count()
}

/// Returns the characters `range` of `text`.
pub fn slice(text: &str, range: Range<usize>) -> &str {
    let start = byte_at(text, range.start);
    let rest = &text[start..];
    &rest[..byte_at(rest, range.end.saturating_sub(range.start))]
}

/// Returns `text` as it is copied.
pub fn written(kind: Kind, text: &str) -> String {
    match kind {
        Kind::Prose => text.replace(THIN_SPACE, ""),
        Kind::Verbatim => text.to_owned(),
        Kind::Table => text
            .lines()
            .filter(|line| line.is_empty() || !line.chars().all(|c| matches!(c, '─' | '┼')))
            .map(|line| {
                line.split('│')
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Appends `parts` to `out`, the first after `before`.
pub fn write_parts(out: &mut String, before: &str, parts: &[Part]) {
    for (i, part) in parts.iter().enumerate() {
        if !out.is_empty() {
            out.push_str(if i == 0 { before } else { part.gap });
        }
        out.push_str(&written(part.kind, &part.text));
    }
}

/// Returns whether `c` belongs to a word.
fn in_word(c: char) -> bool {
    c == '_' || c.is_alphanumeric() || (!c.is_ascii() && !c.is_whitespace() && !is_mark(c))
}

/// Returns whether `c` is punctuation outside ASCII.
fn is_mark(c: char) -> bool {
    matches!(c, '\u{a1}'..='\u{bf}' | '\u{2010}'..='\u{205e}' | '\u{3001}'..='\u{3003}' | '\u{3008}'..='\u{3011}' | '\u{ff01}'..='\u{ff0f}')
}

/// Returns the run of characters around `offset` for which `inside` holds.
fn run_around(text: &str, offset: usize, inside: impl Fn(char) -> bool) -> Range<usize> {
    let chars: Vec<char> = text.chars().collect();
    let offset = offset.min(chars.len());
    let before = chars[..offset]
        .iter()
        .rev()
        .take_while(|c| inside(**c))
        .count();
    let after = chars[offset..].iter().take_while(|c| inside(**c)).count();
    offset - before..offset + after
}

/// Returns the word at character `offset`, or the character there when it is in none.
pub fn word_at(text: &str, offset: usize) -> Range<usize> {
    let word = run_around(text, offset, in_word);
    if word.is_empty() {
        let len = text.chars().count();
        let start = offset.min(len.saturating_sub(1));
        return start..(start + 1).min(len);
    }
    word
}

/// Returns the line at character `offset`, without its line break.
pub fn line_at(text: &str, offset: usize) -> Range<usize> {
    run_around(text, offset, |c| c != '\n')
}

/// Returns whether every text of one list is in the other, in order.
pub fn still_holds(old: &[String], new: &[String]) -> bool {
    let within = |few: &[String], many: &[String]| {
        let mut rest = many.iter();
        few.iter().all(|text| rest.any(|other| other == text))
    };
    within(old, new) || within(new, old)
}

/// Returns the scroll speed in pixels a second for a pointer at `y` of a view `height` tall.
pub fn scroll_speed(y: f64, height: f64) -> f64 {
    let past = if y < 0.0 {
        y
    } else if y > height {
        y - height
    } else {
        return 0.0;
    };
    (past.abs() * SCROLL_PER_PX).clamp(SCROLL_MIN, SCROLL_MAX) * past.signum()
}

/// Returns the area nearest a point, by height first.
pub fn nearest(x: f64, y: f64, areas: &[Area]) -> Option<usize> {
    let gap = |at: f64, start: f64, length: f64| (start - at).max(at - start - length).max(0.0);
    let far = |a: &Area| (gap(y, a.y, a.height), gap(x, a.x, a.width));
    areas
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            let ((ay, ax), (by, bx)) = (far(a), far(b));
            ay.total_cmp(&by).then(ax.total_cmp(&bx))
        })
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(row: usize, piece: usize, offset: usize) -> Place {
        Place { row, piece, offset }
    }

    fn part(gap: &'static str, kind: Kind, text: &str) -> Part {
        Part {
            gap,
            kind,
            text: text.into(),
        }
    }

    #[test]
    fn a_selection_reads_the_same_dragged_up_or_down() {
        let (a, b) = (place(1, 0, 3), place(0, 2, 9));
        assert_eq!(ordered(a, b), (b, a));
        assert_eq!(ordered(b, a), (b, a));
        let (a, b) = (place(1, 1, 3), place(1, 0, 9));
        assert_eq!(ordered(a, b), (b, a));
    }

    #[test]
    fn texts_between_the_ends_are_selected_whole() {
        let (from, to) = (place(1, 1, 3), place(3, 0, 2));
        assert_eq!(span(from, to, 0, 0, 5), None);
        assert_eq!(span(from, to, 1, 0, 5), None);
        assert_eq!(span(from, to, 1, 1, 5), Some(3..5));
        assert_eq!(span(from, to, 1, 2, 5), Some(0..5));
        assert_eq!(span(from, to, 2, 0, 5), Some(0..5));
        assert_eq!(span(from, to, 3, 0, 5), Some(0..2));
        assert_eq!(span(from, to, 3, 1, 5), None);
        assert_eq!(span(from, from, 1, 1, 5), None);
        assert_eq!(
            span(place(0, 0, 0), place(0, usize::MAX, usize::MAX), 0, 4, 5),
            Some(0..5)
        );
        assert_eq!(
            span(place(0, 0, 5), to, 0, 0, 5),
            None,
            "ends at its own end"
        );
        assert_eq!(span(place(0, 0, 0), to, 0, 0, 0), None, "nothing to select");
    }

    #[test]
    fn characters_and_bytes_agree_outside_ascii() {
        let text = "é😀漢a";
        assert_eq!(
            [0, 1, 2, 3, 4, 9].map(|n| byte_at(text, n)),
            [0, 2, 6, 9, 10, 10]
        );
        assert_eq!([0, 2, 6, 9, 10].map(|n| char_at(text, n)), [0, 1, 2, 3, 4]);
        assert_eq!(slice(text, 1..3), "😀漢");
        assert_eq!(slice(text, 3..99), "a");
        assert_eq!(slice(text, 9..12), "");
    }

    #[test]
    fn parts_are_joined_by_their_own_gaps() {
        let mut out = String::new();
        write_parts(
            &mut out,
            "\n\n",
            &[
                part("\n", Kind::Verbatim, "Claude"),
                part("\n", Kind::Prose, "Run \u{2009}make\u{2009} now"),
            ],
        );
        write_parts(
            &mut out,
            "\n\n",
            &[part("\n", Kind::Verbatim, "fn main() {\n    a();\n}")],
        );
        write_parts(&mut out, "\n\n", &[]);
        assert_eq!(out, "Claude\nRun make now\n\nfn main() {\n    a();\n}");
    }

    #[test]
    fn a_tables_cells_are_separated_by_tabs() {
        let drawn = "Name  │  Size\n──────┼──────\na     │  1\n      │  2";
        assert_eq!(written(Kind::Table, drawn), "Name\tSize\na\t1\n\t2");
        assert_eq!(written(Kind::Table, "me  │  Si"), "me\tSi");
        assert_eq!(written(Kind::Verbatim, drawn), drawn);
    }

    #[test]
    fn words_and_lines_are_found_around_a_character() {
        let text = "déjà vu, 漢字 snake_case\nnext";
        assert_eq!(slice(text, word_at(text, 1)), "déjà");
        assert_eq!(slice(text, word_at(text, 4)), "déjà");
        assert_eq!(slice(text, word_at(text, 10)), "漢字");
        assert_eq!(slice(text, word_at(text, 15)), "snake_case");
        assert_eq!(slice("a -- b", word_at("a -- b", 3)), "-");
        assert_eq!(word_at("", 0), 0..0);
        assert_eq!(slice(text, line_at(text, 6)), "déjà vu, 漢字 snake_case");
        assert_eq!(slice(text, line_at(text, 25)), "next");
    }

    #[test]
    fn a_selection_survives_texts_joining_or_leaving_but_not_changing() {
        let texts = |all: &[&str]| all.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>();
        let old = texts(&["title", "output"]);
        assert!(still_holds(&old, &old));
        assert!(still_holds(&old, &texts(&["title", "input", "output"])));
        assert!(still_holds(&old, &texts(&["title"])));
        assert!(!still_holds(&old, &texts(&["title", "output more"])));
        assert!(!still_holds(&old, &texts(&["output", "title"])));
    }

    #[test]
    fn the_view_scrolls_only_past_its_edges_and_faster_further_out() {
        assert_eq!(scroll_speed(0.0, 100.0), 0.0);
        assert_eq!(scroll_speed(100.0, 100.0), 0.0);
        assert_eq!(scroll_speed(-1.0, 100.0), -SCROLL_MIN);
        assert_eq!(scroll_speed(101.0, 100.0), SCROLL_MIN);
        assert!(scroll_speed(140.0, 100.0) > scroll_speed(110.0, 100.0));
        assert_eq!(scroll_speed(9999.0, 100.0), SCROLL_MAX);
    }

    #[test]
    fn text_in_both_directions_is_covered_where_it_is_drawn() {
        let mixed = [(0, 10), (10, 20), (60, 50), (50, 40), (80, 90)];
        assert_eq!(stretches(&mixed), [(0, 20), (40, 20), (80, 10)]);
        assert_eq!(stretches(&[(30, 0)]), [(0, 30)], "never a negative width");
        assert_eq!(stretches(&[(0, 50), (10, 20)]), [(0, 50)]);
        assert!(stretches(&[]).is_empty());
        assert!("שלום".chars().all(turns_text) && "سلام".chars().all(turns_text));
        assert!(!"déjà 漢字 → 😀".chars().any(turns_text));
    }

    #[test]
    fn blank_space_belongs_to_the_nearest_text() {
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        let areas = [
            area(0.0, 0.0, 50.0, 10.0),
            area(60.0, 0.0, 50.0, 10.0),
            area(0.0, 30.0, 200.0, 10.0),
        ];
        assert_eq!(nearest(5.0, 5.0, &areas), Some(0));
        assert_eq!(nearest(57.0, 5.0, &areas), Some(1));
        assert_eq!(nearest(500.0, 5.0, &areas), Some(1));
        assert_eq!(nearest(5.0, 27.0, &areas), Some(2));
        assert_eq!(nearest(5.0, 999.0, &areas), Some(2));
        assert_eq!(nearest(0.0, 0.0, &[]), None);
    }
}
