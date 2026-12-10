//! Binary split tree. The daemon owns it so every attached UI shows the same
//! tiling; UIs only draw the rectangles it produces.

use crate::proto::{Direction, PaneId, PaneRect, SplitDir};

/// The smallest pane. alacritty_terminal needs two columns: a wide
/// character in a grid of one panics it.
pub const MIN_COLS: u16 = 2;
pub const MIN_ROWS: u16 = 1;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Node {
    Leaf(PaneId),
    Split {
        dir: SplitDir,
        a: Box<Node>,
        b: Box<Node>,
    },
}

impl Node {
    /// Replaces the leaf `target` with a split of `target` and `new`.
    pub fn split(&mut self, target: PaneId, new: PaneId, dir: SplitDir) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split {
                    dir,
                    a: Box::new(Node::Leaf(target)),
                    b: Box::new(Node::Leaf(new)),
                };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split(target, new, dir) || b.split(target, new, dir),
        }
    }

    /// Removes a leaf; its sibling takes the parent's place. Returns `None`
    /// when the tree becomes empty.
    pub fn remove(self, target: PaneId) -> Option<Node> {
        match self {
            Node::Leaf(id) if id == target => None,
            leaf @ Node::Leaf(_) => Some(leaf),
            Node::Split { dir, a, b } => match (a.remove(target), b.remove(target)) {
                (Some(a), Some(b)) => Some(Node::Split {
                    dir,
                    a: Box::new(a),
                    b: Box::new(b),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
        }
    }

    pub fn first_leaf(&self) -> PaneId {
        match self {
            Node::Leaf(id) => *id,
            Node::Split { a, .. } => a.first_leaf(),
        }
    }

    /// Lays the tree out in a `cols x rows` cell grid, with one cell of
    /// separator between the two halves of every split. No pane gets less
    /// than the smallest size: in a grid too small for them all, panes
    /// reach past its edge.
    pub fn rects(&self, cols: u16, rows: u16) -> Vec<PaneRect> {
        let mut out = Vec::new();
        self.layout(0, 0, cols, rows, &mut out);
        out
    }

    fn layout(&self, x: u16, y: u16, cols: u16, rows: u16, out: &mut Vec<PaneRect>) {
        match self {
            Node::Leaf(id) => out.push(PaneRect {
                id: *id,
                x,
                y,
                cols: cols.max(MIN_COLS),
                rows: rows.max(MIN_ROWS),
            }),
            Node::Split {
                dir: SplitDir::Horizontal,
                a,
                b,
            } => {
                let (first, second) = halves(cols, MIN_COLS);
                a.layout(x, y, first, rows, out);
                b.layout(x + first + 1, y, second, rows, out);
            }
            Node::Split {
                dir: SplitDir::Vertical,
                a,
                b,
            } => {
                let (first, second) = halves(rows, MIN_ROWS);
                a.layout(x, y, cols, first, out);
                b.layout(x, y + first + 1, cols, second, out);
            }
        }
    }
}

/// `total` cells as two halves around a separator, each at least `min`.
fn halves(total: u16, min: u16) -> (u16, u16) {
    let usable = total.saturating_sub(1).max(2 * min);
    let first = usable / 2;
    (first, usable - first)
}

/// Whether a pane of `cols x rows` has room for a split in `dir`.
pub fn splits(cols: u16, rows: u16, dir: SplitDir) -> bool {
    match dir {
        SplitDir::Horizontal => cols > 2 * MIN_COLS,
        SplitDir::Vertical => rows > 2 * MIN_ROWS,
    }
}

/// The pane next to `from` in `dir`: it must lie entirely on that side and
/// overlap on the other axis; among those the nearest edge wins, then the
/// closest center.
pub fn neighbor(rects: &[PaneRect], from: PaneId, dir: Direction) -> Option<PaneId> {
    let f = rects.iter().find(|r| r.id == from)?;
    let (fx0, fy0, fx1, fy1) = bounds(f);
    rects
        .iter()
        .filter(|r| r.id != from)
        .filter_map(|r| {
            let (x0, y0, x1, y1) = bounds(r);
            let overlap_y = y0 < fy1 && fy0 < y1;
            let overlap_x = x0 < fx1 && fx0 < x1;
            let (ok, gap, center) = match dir {
                Direction::Left => (x1 <= fx0 && overlap_y, fx0 - x1, (y0 + y1) - (fy0 + fy1)),
                Direction::Right => (x0 >= fx1 && overlap_y, x0 - fx1, (y0 + y1) - (fy0 + fy1)),
                Direction::Up => (y1 <= fy0 && overlap_x, fy0 - y1, (x0 + x1) - (fx0 + fx1)),
                Direction::Down => (y0 >= fy1 && overlap_x, y0 - fy1, (x0 + x1) - (fx0 + fx1)),
            };
            ok.then_some((gap, center.abs(), r.id))
        })
        .min()
        .map(|(_, _, id)| id)
}

fn bounds(r: &PaneRect) -> (i32, i32, i32, i32) {
    let (x, y) = (r.x as i32, r.y as i32);
    (x, y, x + r.cols as i32, y + r.rows as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Node {
        // 1 | 2
        //   | -
        //   | 3
        let mut n = Node::Leaf(1);
        assert!(n.split(1, 2, SplitDir::Horizontal));
        assert!(n.split(2, 3, SplitDir::Vertical));
        n
    }

    #[test]
    fn rects_tile_without_overlap() {
        let r = tree().rects(81, 25);
        assert_eq!(
            r[0],
            PaneRect {
                id: 1,
                x: 0,
                y: 0,
                cols: 40,
                rows: 25
            }
        );
        assert_eq!(
            r[1],
            PaneRect {
                id: 2,
                x: 41,
                y: 0,
                cols: 40,
                rows: 12
            }
        );
        assert_eq!(
            r[2],
            PaneRect {
                id: 3,
                x: 41,
                y: 13,
                cols: 40,
                rows: 12
            }
        );
    }

    #[test]
    fn no_pane_is_smaller_than_the_engine_takes() {
        // 1 | 2 | 3 over 4, in grids down to one too small for any of it.
        let mut n = tree();
        assert!(n.split(1, 4, SplitDir::Horizontal));
        for (cols, rows) in [(81, 25), (9, 3), (4, 2), (2, 2), (0, 0)] {
            for r in n.rects(cols, rows) {
                assert!(
                    r.cols >= MIN_COLS && r.rows >= MIN_ROWS,
                    "{r:?} in {cols}x{rows}"
                );
            }
        }
        assert!(splits(5, 1, SplitDir::Horizontal) && !splits(4, 9, SplitDir::Horizontal));
        assert!(splits(2, 3, SplitDir::Vertical) && !splits(9, 2, SplitDir::Vertical));
    }

    #[test]
    fn neighbors() {
        let r = tree().rects(81, 25);
        assert_eq!(neighbor(&r, 1, Direction::Right), Some(2));
        assert_eq!(neighbor(&r, 3, Direction::Left), Some(1));
        assert_eq!(neighbor(&r, 2, Direction::Down), Some(3));
        assert_eq!(neighbor(&r, 3, Direction::Up), Some(2));
        assert_eq!(neighbor(&r, 1, Direction::Left), None);
    }

    #[test]
    fn remove_collapses_parent() {
        let n = tree().remove(2).unwrap();
        let r = n.rects(81, 25);
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(r[1].rows, 25);
        assert!(n.remove(1).unwrap().remove(3).is_none());
    }
}
