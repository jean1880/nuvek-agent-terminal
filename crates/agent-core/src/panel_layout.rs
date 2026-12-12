//! Where the activity panel above the composer puts its cards, and the lines that join them: this
//! session at the top, a card for each agent in rows under it. Pure geometry, in pixels: the app
//! draws the cards as widgets and only the lines by hand.
//!
//! A line never runs behind a card. It leaves the session's card, follows the space above the
//! first row, and reaches a later row down a lane kept free at the panel's left edge.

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
    /// The narrowest a card may be before the row gives up a column.
    pub card_min: f64,
    pub card_max: f64,
    /// Between two cards of a row.
    pub gap: f64,
    /// Between two rows, where the lines run.
    pub level: f64,
    /// The free lane at the left edge, kept only when there is more than one row.
    pub lane: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub root: Rect,
    /// One for each card, in the order given.
    pub cards: Vec<Rect>,
    /// One for each card: the corners of its line, from the session's card to its own.
    pub lines: Vec<Vec<Point>>,
    pub height: f64,
}

/// Lays `count` cards out under the session's within `width`. A panel narrower than one card
/// still gets one column, as wide as the panel.
pub fn layout(width: f64, count: usize, m: &Metrics) -> Layout {
    let width = width.max(1.0);
    let columns_in = |room: f64| -> usize {
        let fit = ((room + m.gap) / (m.card_min + m.gap)).floor();
        // `as` saturates, and a NaN is 0.
        (fit as usize).clamp(1, count.max(1))
    };
    let one_row = columns_in(width) >= count;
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
    let cards: Vec<Rect> = (0..count)
        .map(|i| {
            let (row, column) = (i / columns, i % columns);
            Rect {
                x: left + (card_w + m.gap) * column as f64,
                y: root.bottom() + m.level + (m.card_height + m.level) * row as f64,
                w: card_w,
                h: m.card_height,
            }
        })
        .collect();
    let lines = cards
        .iter()
        .enumerate()
        .map(|(i, card)| line(&root, card, i / columns, lane / 2.0, m))
        .collect();
    let height = cards.last().map_or(root.bottom(), Rect::bottom);
    Layout {
        root,
        cards,
        lines,
        height,
    }
}

fn line(root: &Rect, card: &Rect, row: usize, lane: f64, m: &Metrics) -> Vec<Point> {
    let first = root.bottom() + m.level / 2.0;
    let above = card.y - m.level / 2.0;
    let (from, to) = (root.centre(), card.centre());
    let mut points = vec![
        Point {
            x: from,
            y: root.bottom(),
        },
        Point { x: from, y: first },
    ];
    if row > 0 {
        points.push(Point { x: lane, y: first });
        points.push(Point { x: lane, y: above });
    }
    points.push(Point { x: to, y: above });
    points.push(Point { x: to, y: card.y });
    points.dedup();
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: Metrics = Metrics {
        root_height: 40.0,
        card_height: 60.0,
        card_min: 180.0,
        card_max: 260.0,
        gap: 12.0,
        level: 28.0,
        lane: 20.0,
    };

    fn crosses(a: Point, b: Point, r: &Rect) -> bool {
        a.x.min(b.x) < r.right()
            && a.x.max(b.x) > r.x
            && a.y.min(b.y) < r.bottom()
            && a.y.max(b.y) > r.y
    }

    /// Whatever the width and the number of cards: everything is inside the panel, no two cards
    /// touch, and each line joins the session to its card, square, behind no card.
    #[test]
    fn cards_and_lines_never_cross_at_any_size() {
        for width in (40..1400).step_by(37) {
            let width = f64::from(width);
            for count in 0..14 {
                let l = layout(width, count, &M);
                assert_eq!((l.cards.len(), l.lines.len()), (count, count));
                for (i, card) in l.cards.iter().enumerate() {
                    let at = format!("card {i} of {count} at {width}");
                    assert!(card.x >= 0.0 && card.right() <= width + 0.01, "{at}");
                    assert!(card.bottom() <= l.height, "{at}");
                    assert!(card.y >= l.root.bottom() + M.level, "{at}");
                    for other in &l.cards[i + 1..] {
                        assert!(
                            card.right() <= other.x
                                || other.right() <= card.x
                                || card.bottom() <= other.y,
                            "{at}"
                        );
                    }
                    let line = &l.lines[i];
                    let (first, last) = (line[0], line[line.len() - 1]);
                    assert_eq!((first.x, first.y), (l.root.centre(), l.root.bottom()));
                    assert_eq!((last.x, last.y), (card.centre(), card.y));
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

    #[test]
    fn a_row_that_fits_is_centred_and_keeps_no_lane() {
        let l = layout(800.0, 2, &M);
        assert_eq!(l.cards[0].y, l.cards[1].y);
        assert_eq!(l.cards[0].w, M.card_max);
        assert_eq!(l.cards[0].x, 800.0 - l.cards[1].right());
        // One card sits straight under the session: its line has no corner.
        let one = layout(800.0, 1, &M);
        assert!(one.lines[0].iter().all(|p| p.x == 400.0));
    }

    #[test]
    fn no_card_leaves_the_session_alone() {
        let l = layout(800.0, 0, &M);
        assert_eq!(l.height, M.root_height);
    }
}
