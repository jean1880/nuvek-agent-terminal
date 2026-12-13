//! Where the activity panel above the composer puts its cards, and the lines that join them: this
//! session at the top, and under it a card for each agent, each below the one that started it.
//! Pure geometry, in pixels: the app draws the cards as widgets and only the lines by hand.
//!
//! What the session started is laid out as blocks, each an agent with everything under it, in
//! rows. A block is a tree (a card over its children) while that fits across the panel, and else
//! an outline: one column, each child indented under its starter. A line never runs behind a
//! card: it follows the spaces between rows, and reaches a later row of blocks down a lane kept
//! free at the panel's left edge.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    fn centre(&self) -> f64 {
        self.x + self.w / 2.0
    }
}

/// The sizes a layout is made from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// The session's card.
    pub root_height: f64,
    pub card_height: f64,
    /// The narrowest a card can be drawn at all: what an outline's indents leave its deepest.
    pub card_least: f64,
    /// The narrowest a card may be before the row gives up a column.
    pub card_min: f64,
    pub card_max: f64,
    /// Between two cards of a row, and between two of an outline.
    pub gap: f64,
    /// Between two rows, where the lines run.
    pub level: f64,
    /// The free lane at the left edge, kept only when there is more than one row of blocks.
    pub lane: f64,
    /// How far an outline sets a child in from its starter, while there is room.
    pub indent: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub root: Rect,
    /// One for each card, in the order given.
    pub cards: Vec<Rect>,
    /// One for each card: the corners of its line, from its starter's card to its own.
    pub lines: Vec<Vec<Point>>,
    pub height: f64,
}

/// The point `part` (0 to 1) of the way along `line`, and the direction the line runs there, one
/// unit long. `None`: the line has no length.
pub fn along(line: &[Point], part: f64) -> Option<(Point, Point)> {
    let length = |a: Point, b: Point| (b.x - a.x).hypot(b.y - a.y);
    let total: f64 = line.windows(2).map(|s| length(s[0], s[1])).sum();
    let mut left = total * part.clamp(0.0, 1.0);
    let mut found = None;
    for stretch in line.windows(2) {
        let (a, b) = (stretch[0], stretch[1]);
        let len = length(a, b);
        if len <= 0.0 {
            continue;
        }
        let run = Point {
            x: (b.x - a.x) / len,
            y: (b.y - a.y) / len,
        };
        let step = left.min(len);
        let at = Point {
            x: a.x + run.x * step,
            y: a.y + run.y * step,
        };
        found = Some((at, run));
        if left <= len {
            break;
        }
        left -= len;
    }
    found
}

/// The cards as a tree: who each one hangs from (`None`: the session), and what hangs from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    pub parents: Vec<Option<usize>>,
    pub children: Vec<Vec<usize>>,
    pub tops: Vec<usize>,
}

impl Tree {
    /// `parents[i]` is the card that started card `i`. One that names no card, or that would go
    /// round in a circle, hangs from the session: no card is ever left out.
    pub fn new(parents: &[Option<usize>]) -> Self {
        let count = parents.len();
        let mut tree = Self {
            parents: vec![None; count],
            children: vec![Vec::new(); count],
            tops: Vec::new(),
        };
        for (card, parent) in parents.iter().enumerate() {
            let parent = parent.filter(|p| *p < count);
            // Following the links already accepted from the parent must not come back here.
            let circle = std::iter::successors(parent, |at| tree.parents[*at]).any(|at| at == card);
            match parent.filter(|_| !circle) {
                Some(parent) => {
                    tree.parents[card] = Some(parent);
                    tree.children[parent].push(card);
                }
                None => tree.tops.push(card),
            }
        }
        tree
    }

    /// How many cards stand side by side at the bottom of `card`'s tree.
    fn leaves(&self, card: usize) -> usize {
        let under: usize = self.children[card].iter().map(|c| self.leaves(*c)).sum();
        under.max(1)
    }

    /// How many levels are under `card`.
    fn depth(&self, card: usize) -> usize {
        let under = self.children[card].iter().map(|c| self.depth(*c) + 1);
        under.max().unwrap_or(0)
    }

    /// The card an arrow key goes to from `card`: its starter, the first one it started, or the
    /// sibling before or after it. `None`: there is none that way.
    pub fn step(&self, card: usize, to: Step) -> Option<usize> {
        let parent = *self.parents.get(card)?;
        let siblings = parent.map_or(&self.tops, |p| &self.children[p]);
        let at = siblings.iter().position(|c| *c == card)?;
        match to {
            Step::Starter => parent,
            Step::Started => self.children[card].first().copied(),
            Step::Before => at.checked_sub(1).map(|i| siblings[i]),
            Step::After => siblings.get(at + 1).copied(),
        }
    }
}

/// A move along the lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Starter,
    Started,
    Before,
    After,
}

/// Lays `tree`'s cards out under the session's within `width`. A panel narrower than one card
/// still gets one column, as wide as the panel.
pub fn layout(width: f64, tree: &Tree, m: &Metrics) -> Layout {
    let width = width.max(1.0);
    let wanted: usize = tree.tops.iter().map(|t| tree.leaves(*t)).sum();
    let columns_in = |room: f64| -> usize {
        let fit = ((room + m.gap) / (m.card_min + m.gap)).floor();
        // `as` saturates, and a NaN is 0.
        (fit as usize).clamp(1, wanted.max(1))
    };
    let one_row = columns_in(width) >= wanted;
    let lane = if one_row {
        0.0
    } else {
        m.lane.min(width / 2.0)
    };
    let room = width - lane;
    let columns = columns_in(room);
    let card_w = ((room - m.gap * (columns - 1) as f64) / columns as f64)
        .min(m.card_max)
        .max(1.0);

    let root_w = room.min(m.card_max);
    let root = Rect {
        x: lane + (room - root_w) / 2.0,
        y: 0.0,
        w: root_w,
        h: m.root_height,
    };
    // Rows share their columns, so a short last row starts where the others do.
    let used = card_w * columns as f64 + m.gap * (columns - 1) as f64;
    let left = lane + (room - used) / 2.0;
    let nowhere = Rect {
        x: left,
        y: 0.0,
        w: card_w,
        h: m.card_height,
    };
    let mut out = Placing {
        tree,
        m,
        left,
        card_w,
        cards: vec![nowhere; tree.parents.len()],
        lines: vec![Vec::new(); tree.parents.len()],
    };
    let (mut column, mut first_row) = (0, true);
    let (mut top, mut bottom) = (root.bottom() + m.level, root.bottom());
    for &block in &tree.tops {
        let leaves = tree.leaves(block);
        let as_tree = leaves <= columns;
        let takes = if as_tree { leaves } else { 1 };
        if column + takes > columns {
            (column, first_row) = (0, false);
            top = bottom + m.level;
        }
        let end = if as_tree {
            out.tree(block, column, top)
        } else {
            out.outline(block, column, top)
        };
        bottom = bottom.max(end);
        column += takes;
        let lane = (!first_row).then_some(lane / 2.0);
        out.lines[block] = from_session(&root, &out.cards[block], lane, m);
    }
    Layout {
        root,
        height: bottom,
        cards: out.cards,
        lines: out.lines,
    }
}

struct Placing<'a> {
    tree: &'a Tree,
    m: &'a Metrics,
    left: f64,
    card_w: f64,
    cards: Vec<Rect>,
    lines: Vec<Vec<Point>>,
}

impl Placing<'_> {
    /// Places `card` at `y` over its children, its leaves from `column` on. Returns the bottom.
    fn tree(&mut self, card: usize, column: usize, y: f64) -> f64 {
        let mut next = column;
        let below = y + self.m.card_height + self.m.level;
        let mut bottom = y + self.m.card_height;
        for &child in &self.tree.children[card] {
            bottom = bottom.max(self.tree(child, next, below));
            next += self.tree.leaves(child);
        }
        let children = &self.tree.children[card];
        let x = match (children.first(), children.last()) {
            (Some(a), Some(b)) => (self.cards[*a].x + self.cards[*b].x) / 2.0,
            _ => self.left + (self.card_w + self.m.gap) * column as f64,
        };
        self.cards[card] = Rect {
            x,
            y,
            w: self.card_w,
            h: self.m.card_height,
        };
        let from = self.cards[card];
        let between = from.bottom() + self.m.level / 2.0;
        for &child in &self.tree.children[card] {
            let to = self.cards[child];
            self.lines[child] = corners([
                (from.centre(), from.bottom()),
                (from.centre(), between),
                (to.centre(), between),
                (to.centre(), to.y),
            ]);
        }
        bottom
    }

    /// Places `card` and everything under it in one column, a child set in from its starter,
    /// with the line down its left side. Returns the bottom.
    fn outline(&mut self, card: usize, column: usize, y: f64) -> f64 {
        let spare = (self.card_w - self.m.card_least).max(0.0);
        let depth = self.tree.depth(card).max(1) as f64;
        // However deep it goes, the deepest keeps the width a card needs, so a very long chain
        // is set in less and less.
        let indent = self.m.indent.min(spare / depth);
        let x = self.left + (self.card_w + self.m.gap) * column as f64;
        let right = x + self.card_w;
        self.indented(card, x, right, indent, y)
    }

    fn indented(&mut self, card: usize, x: f64, right: f64, indent: f64, y: f64) -> f64 {
        self.cards[card] = Rect {
            x,
            y,
            w: (right - x).max(1.0),
            h: self.m.card_height,
        };
        let mut bottom = y + self.m.card_height;
        let down = x + indent / 2.0;
        for &child in &self.tree.children[card] {
            let top = bottom + self.m.gap;
            bottom = self.indented(child, x + indent, right, indent, top);
            let middle = top + self.m.card_height / 2.0;
            self.lines[child] = corners([
                (down, y + self.m.card_height),
                (down, middle),
                (x + indent, middle),
            ]);
        }
        bottom
    }
}

/// The session's line to `card`, down the lane at `lane` when its row is not the first.
fn from_session(root: &Rect, card: &Rect, lane: Option<f64>, m: &Metrics) -> Vec<Point> {
    let first = root.bottom() + m.level / 2.0;
    let above = card.y - m.level / 2.0;
    let (from, to) = (root.centre(), card.centre());
    let start = [(from, root.bottom()), (from, first)];
    let end = [(to, above), (to, card.y)];
    let lane = lane.map(|x| [(x, first), (x, above)]);
    corners(
        start
            .into_iter()
            .chain(lane.into_iter().flatten())
            .chain(end),
    )
}

fn corners(points: impl IntoIterator<Item = (f64, f64)>) -> Vec<Point> {
    let mut points: Vec<Point> = points.into_iter().map(|(x, y)| Point { x, y }).collect();
    points.dedup();
    points
}

/// How many pixels the arrow keys on the panel's resize handle move its height by.
pub const RESIZE_STEP: i32 = 24;
/// The room kept for the transcript above the open panel: a few lines of it.
pub const TRANSCRIPT_LEAST: i32 = 96;

/// The least and the most the open panel's scrolling cards may be tall, in pixels, in a thread view
/// `view` tall. `others`: what else sits in the column under the transcript (the composer and
/// whatever shows above it), `chrome`: the panel's own header, footer and handle, which is not
/// cards, and `row`: one card row. From one row up to where [`TRANSCRIPT_LEAST`] of the
/// transcript remains, the composer always whole. Never inverted, however small the view.
pub fn height_limits(view: i32, others: i32, chrome: i32, row: i32) -> (i32, i32) {
    let least = row.max(1);
    let most = view - others - chrome - TRANSCRIPT_LEAST;
    (least, most.max(least))
}

/// `want` held to `limits` ([`height_limits`]).
pub fn clamp_height(want: i32, limits: (i32, i32)) -> i32 {
    want.clamp(limits.0, limits.1.max(limits.0))
}

/// Which card takes the keyboard focus when the card at `at` goes, given which cards go (`gone`,
/// in card order): the nearest one before it that stays (the one it hangs from comes first in
/// the order), else the nearest after it. `None`: no card stays, so the panel takes it.
pub fn focus_after_removal(gone: &[bool], at: usize) -> Option<usize> {
    let stays = |i: &usize| !gone.get(*i).copied().unwrap_or(true);
    (0..at.min(gone.len()))
        .rev()
        .find(stays)
        .or_else(|| (at + 1..gone.len()).find(stays))
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: Metrics = Metrics {
        root_height: 40.0,
        card_height: 60.0,
        card_least: 120.0,
        card_min: 180.0,
        card_max: 260.0,
        gap: 12.0,
        level: 28.0,
        lane: 20.0,
        indent: 18.0,
    };

    fn flat(count: usize) -> Tree {
        Tree::new(&vec![None; count])
    }

    fn crosses(a: Point, b: Point, r: &Rect) -> bool {
        a.x.min(b.x) < r.right()
            && a.x.max(b.x) > r.x
            && a.y.min(b.y) < r.bottom()
            && a.y.max(b.y) > r.y
    }

    /// Whatever the width, the number of cards and who started whom: everything is inside the
    /// panel, no two cards touch, and each line joins a card to its starter's, square, behind no
    /// card.
    #[test]
    fn cards_and_lines_never_cross_at_any_size() {
        // Every third card started by an earlier one, a chain four deep, a wide pair, and none.
        let shapes: [fn(usize) -> Option<usize>; 4] = [
            |i| (i % 3 != 0).then_some(i / 2),
            |i| (i % 5 != 0).then(|| i - 1),
            |i| (i > 1).then_some(i % 2),
            |_| None,
        ];
        for width in (150..1400).step_by(37) {
            for (shape, count) in (0..shapes.len()).flat_map(|s| (0..14).map(move |n| (s, n))) {
                let parents: Vec<_> = (0..count).map(shapes[shape]).collect();
                let tree = Tree::new(&parents);
                let width = f64::from(width);
                let l = layout(width, &tree, &M);
                assert_eq!((l.cards.len(), l.lines.len()), (count, count));
                for (i, card) in l.cards.iter().enumerate() {
                    let at = format!("shape {shape}, card {i} of {count} at {width}");
                    assert!(card.x >= 0.0 && card.right() <= width + 0.01, "{at}");
                    assert!(card.w >= 100.0, "{at}: squeezed to {}", card.w);
                    assert!(card.bottom() <= l.height, "{at}");
                    for other in &l.cards[i + 1..] {
                        assert!(
                            card.right() <= other.x
                                || other.right() <= card.x
                                || card.bottom() <= other.y
                                || other.bottom() <= card.y,
                            "{at}: {card:?} {other:?}"
                        );
                    }
                    let starter = tree.parents[i].map_or(l.root, |p| l.cards[p]);
                    assert!(card.y > starter.bottom(), "{at}: not below its starter");
                    let line = &l.lines[i];
                    let (first, last) = (line[0], line[line.len() - 1]);
                    assert_eq!(first.y, starter.bottom(), "{at}");
                    assert!(first.x > starter.x && first.x < starter.right(), "{at}");
                    let on_top = (last.x, last.y) == (card.centre(), card.y);
                    let on_side = (last.x, last.y) == (card.x, card.y + card.h / 2.0);
                    assert!(on_top || on_side, "{at}: {line:?} misses {card:?}");
                    for pair in line.windows(2) {
                        assert!(
                            pair[0].x == pair[1].x || pair[0].y == pair[1].y,
                            "{at}: {line:?}"
                        );
                        assert!(
                            !l.cards.iter().any(|c| crosses(pair[0], pair[1], c)),
                            "{at}: {line:?}"
                        );
                    }
                }
            }
        }
    }

    /// A chain far deeper than any agent makes, ending in two, stays in the panel.
    #[test]
    fn a_very_deep_outline_keeps_to_the_panel() {
        let mut parents: Vec<_> = (0..81_usize).map(|i| i.checked_sub(1)).collect();
        parents.push(Some(79));
        let l = layout(360.0, &Tree::new(&parents), &M);
        for card in &l.cards {
            assert!(card.w >= M.card_least - 0.01 && card.right() <= 360.01);
        }
        assert!(l.cards[81].y >= l.cards[80].bottom());
    }

    #[test]
    fn a_point_moves_along_a_line_and_round_its_corners() {
        let line = corners([(0.0, 0.0), (0.0, 10.0), (30.0, 10.0)]);
        let at = |part| along(&line, part).expect("a line");
        let (right, down) = (Point { x: 1.0, y: 0.0 }, Point { x: 0.0, y: 1.0 });
        assert_eq!(at(0.0), (Point { x: 0.0, y: 0.0 }, down));
        assert_eq!(at(0.5), (Point { x: 10.0, y: 10.0 }, right));
        assert_eq!(at(7.0), (Point { x: 30.0, y: 10.0 }, right));
        assert_eq!(along(&[], 0.5), None);
        assert_eq!(along(&[line[0], line[0]], 0.5), None);
    }

    #[test]
    fn a_row_that_fits_is_centred_and_keeps_no_lane() {
        let l = layout(800.0, &flat(2), &M);
        assert_eq!(l.cards[0].y, l.cards[1].y);
        assert_eq!(l.cards[0].w, M.card_max);
        assert_eq!(l.cards[0].x, 800.0 - l.cards[1].right());
        // One card sits straight under the session: its line has no corner.
        let one = layout(800.0, &flat(1), &M);
        assert!(one.lines[0].iter().all(|p| p.x == 400.0));
        assert_eq!(layout(800.0, &flat(0), &M).height, M.root_height);
    }

    #[test]
    fn a_child_is_one_row_below_its_starter_then_indented_when_narrow() {
        let tree = Tree::new(&[None, Some(0), Some(0)]);
        let wide = layout(800.0, &tree, &M);
        assert_eq!(wide.cards[1].y, wide.cards[0].bottom() + M.level);
        assert_eq!(wide.cards[1].y, wide.cards[2].y);
        assert_eq!(
            wide.cards[0].centre(),
            (wide.cards[1].centre() + wide.cards[2].centre()) / 2.0
        );
        let narrow = layout(300.0, &tree, &M);
        assert_eq!(narrow.cards[1].x, narrow.cards[0].x + M.indent);
        assert_eq!(narrow.cards[1].x, narrow.cards[2].x);
        assert!(narrow.cards[2].y > narrow.cards[1].bottom());
    }

    #[test]
    fn an_unknown_or_circular_starter_hangs_from_the_session() {
        let tree = Tree::new(&[Some(9), Some(2), Some(1), Some(3)]);
        assert_eq!(tree.parents, [None, Some(2), None, None]);
        assert_eq!(tree.tops, [0, 2, 3]);
        let round = Tree::new(&[Some(1), Some(2), Some(0)]);
        assert_eq!(round.parents, [Some(1), Some(2), None]);
    }

    #[test]
    fn the_arrow_keys_follow_the_lines() {
        let tree = Tree::new(&[None, Some(0), None, Some(0)]);
        assert_eq!(tree.step(0, Step::Started), Some(1));
        assert_eq!(tree.step(1, Step::After), Some(3));
        assert_eq!(tree.step(3, Step::Before), Some(1));
        assert_eq!(tree.step(3, Step::Starter), Some(0));
        assert_eq!(tree.step(0, Step::After), Some(2));
        assert_eq!(tree.step(0, Step::Starter), None);
        assert_eq!(tree.step(2, Step::Started), None);
        assert_eq!(tree.step(2, Step::After), None);
        assert_eq!(tree.step(7, Step::After), None);
    }

    #[test]
    fn the_open_panel_keeps_a_row_and_leaves_room_for_the_transcript() {
        // 900 tall, 300 of composer and the rest, 80 of the panel's own, rows of 70.
        assert_eq!(
            height_limits(900, 300, 80, 70),
            (70, 900 - 300 - 80 - TRANSCRIPT_LEAST)
        );
        // A view too small for the least still gets one row, never an inverted range.
        assert_eq!(height_limits(300, 280, 80, 70), (70, 70));
        assert_eq!(height_limits(0, 0, 0, 0), (1, 1));
        let limits = height_limits(900, 300, 80, 70);
        assert_eq!(clamp_height(10, limits), 70);
        assert_eq!(clamp_height(200, limits), 200);
        assert_eq!(clamp_height(5000, limits), limits.1);
        // A window made smaller pulls a chosen height back inside.
        let smaller = height_limits(500, 300, 80, 70);
        assert_eq!(clamp_height(400, smaller), smaller.1);
    }

    #[test]
    fn focus_goes_to_a_neighbour_that_stays() {
        // The one before it that stays, else the one after.
        assert_eq!(focus_after_removal(&[false, true, false], 1), Some(0));
        assert_eq!(focus_after_removal(&[true, true, false], 1), Some(2));
        assert_eq!(focus_after_removal(&[true, false, true], 2), Some(1));
        assert_eq!(focus_after_removal(&[true, true], 0), None);
        assert_eq!(focus_after_removal(&[], 0), None);
        assert_eq!(focus_after_removal(&[true], 5), None);
    }
}
