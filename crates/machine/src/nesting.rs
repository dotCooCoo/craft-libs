//! Which closed contours enclose which paths, for the cut order and for weld.
//!
//! The contours' boxes go into one [`BoxTree`], and the edges of each contour that may enclose
//! something into another, built once. A test then reads the few edges near it.

use crate::job::{BBoxMm, find_bbox};

type Point = (f64, f64);

/// Distance, mm, within which a point counts as lying on an edge.
const ON_EDGE_MM: f64 = 1e-6;
/// Work charged for each enclosed path found, for the memory the pair takes.
const PAIR_WORK: u64 = 32;

/// When a contour counts as enclosing a path whose box lies strictly inside its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// The path's first point is inside the contour (even-odd).
    FirstPoint,
    /// No part of the path is outside the contour. Touching it from inside is allowed.
    Whole,
}

/// Finding the nesting takes more than the allowed work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TooMuchWork;

pub(crate) fn is_closed(path: &[Point]) -> bool {
    path.len() > 2 && path.first() == path.last()
}

/// The box of each path; an empty path has an empty box at the origin.
pub(crate) fn boxes(paths: &[Vec<Point>]) -> Vec<BBoxMm> {
    paths.iter().map(|p| find_bbox(core::slice::from_ref(p)).unwrap_or((0.0, 0.0, 0.0, 0.0))).collect()
}

/// Finds the closed contours that enclose each path, in ascending order. `boxes` are the paths'
/// boxes. `work` grows by the tree nodes visited and a charge for each pair found.
pub(crate) fn nest(paths: &[Vec<Point>], boxes: &[BBoxMm], rule: Rule, work: &mut u64, max_work: u64) -> Result<Vec<Vec<usize>>, TooMuchWork> {
    let (closed, closed_boxes): (Vec<usize>, Vec<BBoxMm>) =
        paths.iter().zip(boxes).enumerate().filter(|(_, (p, _))| is_closed(p)).map(|(i, (_, b))| (i, *b)).unzip();
    let contours = BoxTree::tiled(&closed_boxes);
    let mut edges: Vec<Option<Edges>> = closed.iter().map(|_| None).collect();
    let mut containers = Vec::with_capacity(paths.len());
    let mut candidates = Vec::new();
    for (path, ib) in paths.iter().zip(boxes) {
        candidates.clear();
        contours.search(work, |ob| ib.0 > ob.0 && ib.1 > ob.1 && ib.2 < ob.2 && ib.3 < ob.3, |k| candidates.push(k));
        let mut found = Vec::new();
        for &k in &candidates {
            let (Some(slot), Some(&outer)) = (edges.get_mut(k), closed.get(k)) else { continue };
            let Some(contour) = paths.get(outer) else { continue };
            let outline = slot.get_or_insert_with(|| Edges::new(contour));
            let enclosed = match rule {
                Rule::FirstPoint => path.first().is_some_and(|&p| outline.contains(p, work)),
                Rule::Whole => outline.holds(path, work, max_work)?,
            };
            if enclosed {
                found.push(outer);
                *work += PAIR_WORK;
            }
            if *work > max_work {
                return Err(TooMuchWork);
            }
        }
        if *work > max_work {
            return Err(TooMuchWork);
        }
        found.sort_unstable();
        containers.push(found);
    }
    Ok(containers)
}

/// Where a point lies against a contour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Inside,
    Outside,
    OnEdge,
}

/// The edges of one closed contour.
struct Edges {
    ends: Vec<(Point, Point)>,
    tree: BoxTree,
}

impl Edges {
    fn new(contour: &[Point]) -> Edges {
        let ends: Vec<(Point, Point)> = contour.iter().copied().zip(contour.iter().copied().skip(1)).collect();
        let boxes: Vec<BBoxMm> = ends.iter().map(|&(a, b)| edge_box(a, b)).collect();
        Edges { tree: BoxTree::in_order(boxes, (0..ends.len()).collect()), ends }
    }

    /// Even-odd test: the edges that a ray to the left of `p` crosses are counted. An edge holds
    /// its upper end and not its lower one, and a point on an edge counts as right of it.
    fn contains(&self, p: Point, work: &mut u64) -> bool {
        let mut odd = false;
        self.tree.search(
            work,
            |b| b.0 <= p.1 && p.1 < b.2 && b.1 <= p.0,
            |k| {
                if let Some(&(a, b)) = self.ends.get(k) {
                    odd ^= right_of(p, a, b);
                }
            },
        );
        odd
    }

    fn side(&self, p: Point, work: &mut u64) -> Side {
        let mut on_edge = false;
        self.near(edge_box(p, p), work, |a, b| on_edge |= distance(p, a, b) <= ON_EDGE_MM);
        if on_edge {
            Side::OnEdge
        } else if self.contains(p, work) {
            Side::Inside
        } else {
            Side::Outside
        }
    }

    /// Calls `found` with each edge whose box comes within `ON_EDGE_MM` of `area`.
    fn near(&self, area: BBoxMm, work: &mut u64, mut found: impl FnMut(Point, Point)) {
        let (top, left) = (area.0 - ON_EDGE_MM, area.1 - ON_EDGE_MM);
        let (bottom, right) = (area.2 + ON_EDGE_MM, area.3 + ON_EDGE_MM);
        self.tree.search(
            work,
            |b| b.0 <= bottom && b.2 >= top && b.1 <= right && b.3 >= left,
            |k| {
                if let Some(&(a, b)) = self.ends.get(k) {
                    found(a, b);
                }
            },
        );
    }

    /// Whether all of `path` is inside the contour or on its edge, with some of it inside.
    ///
    /// Each segment is cut where it meets the contour, so a piece is on one side as a whole and
    /// its middle tells which. A segment that meets nothing is on the side where the one before
    /// it ended. An error once `work` passes `max_work`.
    fn holds(&self, path: &[Point], work: &mut u64, max_work: u64) -> Result<bool, TooMuchWork> {
        let mut any_inside = false;
        let mut ended_inside = false;
        let mut cuts: Vec<f64> = Vec::new();
        for (&a, &b) in path.iter().zip(path.iter().skip(1)) {
            *work += 1;
            if *work > max_work {
                return Err(TooMuchWork);
            }
            if a == b {
                continue;
            }
            cuts.clear();
            self.near(edge_box(a, b), work, |c, d| meetings((a, b), (c, d), &mut cuts));
            if *work > max_work {
                return Err(TooMuchWork);
            }
            if cuts.is_empty() && ended_inside {
                continue;
            }
            cuts.extend([0.0, 1.0]);
            cuts.sort_unstable_by(f64::total_cmp);
            cuts.dedup();
            for (&from, &to) in cuts.iter().zip(cuts.iter().skip(1)) {
                let side = self.side(at(a, b, from + (to - from) * 0.5), work);
                if side == Side::Outside {
                    return Ok(false);
                }
                if *work > max_work {
                    return Err(TooMuchWork);
                }
                ended_inside = side == Side::Inside;
                any_inside |= ended_inside;
            }
        }
        Ok(any_inside)
    }
}

fn edge_box(a: Point, b: Point) -> BBoxMm {
    (a.1.min(b.1), a.0.min(b.0), a.1.max(b.1), a.0.max(b.0))
}

fn at(a: Point, b: Point, t: f64) -> Point {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

/// Whether `p`, at a height within the edge `ab`, is right of the edge or on it.
fn right_of(p: Point, a: Point, b: Point) -> bool {
    if p.0 >= a.0.max(b.0) {
        return true;
    }
    let (dy, dx) = (b.1 - a.1, a.0 - b.0);
    let offset = dy * p.0 + dx * p.1 - (dy * a.0 + dx * a.1);
    if b.1 > a.1 { offset >= 0.0 } else { offset <= 0.0 }
}

/// The parameter on `ab` of the point nearest to `p`.
fn nearest(p: Point, a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length2 = dx * dx + dy * dy;
    if length2 > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length2).clamp(0.0, 1.0) } else { 0.0 }
}

fn distance(p: Point, a: Point, b: Point) -> f64 {
    let q = at(a, b, nearest(p, a, b));
    (p.0 - q.0).hypot(p.1 - q.1)
}

/// Adds the parameters on `ab` where the edge `cd` crosses it, touches it, or begins or ends on it.
fn meetings((a, b): (Point, Point), (c, d): (Point, Point), cuts: &mut Vec<f64>) {
    let turn = |p: Point| (d.0 - c.0) * (p.1 - c.1) - (d.1 - c.1) * (p.0 - c.0);
    let (from, to) = (turn(a), turn(b));
    if from != to && ((from <= 0.0 && to >= 0.0) || (from >= 0.0 && to <= 0.0)) {
        let t = from / (from - to);
        if distance(at(a, b, t), c, d) <= ON_EDGE_MM {
            cuts.push(t);
        }
    }
    for p in [c, d] {
        if distance(p, a, b) <= ON_EDGE_MM {
            cuts.push(nearest(p, a, b));
        }
    }
}

/// A fixed set of boxes in a tree, each node holding the box around up to `WIDTH` children.
struct BoxTree {
    /// The boxes in tree order, then the nodes above them, up to one root.
    levels: Vec<Vec<BBoxMm>>,
    /// The index that each box of the first level was given with.
    items: Vec<usize>,
}

impl BoxTree {
    const WIDTH: usize = 8;

    /// A tree over boxes in any order: columns with about as many nodes as there are columns, each
    /// sorted downward.
    fn tiled(boxes: &[BBoxMm]) -> BoxTree {
        let of = |i: usize| boxes.get(i).copied().unwrap_or_default();
        let across = |i: &usize| of(*i).1 * 0.5 + of(*i).3 * 0.5;
        let down = |i: &usize| of(*i).0 * 0.5 + of(*i).2 * 0.5;
        let mut items: Vec<usize> = (0..boxes.len()).collect();
        items.sort_unstable_by(|a, b| across(a).total_cmp(&across(b)).then(a.cmp(b)));
        let column = (boxes.len().div_ceil(Self::WIDTH).isqrt() + 1) * Self::WIDTH;
        for part in items.chunks_mut(column) {
            part.sort_unstable_by(|a, b| down(a).total_cmp(&down(b)).then(a.cmp(b)));
        }
        BoxTree::in_order(items.iter().map(|&i| of(i)).collect(), items)
    }

    /// A tree over boxes whose neighbors in the list lie near each other, such as the edges of a
    /// contour. `items` are their indexes.
    fn in_order(boxes: Vec<BBoxMm>, items: Vec<usize>) -> BoxTree {
        let mut level = boxes;
        let mut levels = Vec::new();
        while level.len() > 1 {
            let above = level.chunks(Self::WIDTH).filter_map(|c| c.iter().copied().reduce(around)).collect();
            levels.push(core::mem::replace(&mut level, above));
        }
        levels.push(level);
        BoxTree { levels, items }
    }

    /// Calls `found` with the index of each box that is `wanted`. A box around a wanted one has to
    /// be wanted too. `work` grows by the nodes visited.
    fn search(&self, work: &mut u64, wanted: impl Fn(&BBoxMm) -> bool, mut found: impl FnMut(usize)) {
        let mut open = vec![(self.levels.len().saturating_sub(1), 0)];
        while let Some((level, n)) = open.pop() {
            *work += 1;
            let Some(b) = self.levels.get(level).and_then(|l| l.get(n)) else { continue };
            if !wanted(b) {
                continue;
            }
            if level > 0 {
                let count = self.levels.get(level - 1).map_or(0, Vec::len);
                let first = n * Self::WIDTH;
                open.extend((first..(first + Self::WIDTH).min(count)).map(|child| (level - 1, child)));
            } else if let Some(&item) = self.items.get(n) {
                found(item);
            }
        }
    }
}

fn around(a: BBoxMm, b: BBoxMm) -> BBoxMm {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_geom::{BezPath, FillRule, hit::fill_contains};

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Vec<Point> {
        vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)]
    }

    /// A 100,000-point circle of radius 1000 mm with 4,000 small squares inside.
    fn detailed_outline() -> Vec<Vec<Point>> {
        let mut circle: Vec<Point> = (0..100_000u32)
            .map(|i| {
                let (s, c) = (f64::from(i) * core::f64::consts::TAU / 100_000.0).sin_cos();
                (1000.0 + 1000.0 * c, 1000.0 + 1000.0 * s)
            })
            .collect();
        circle.push(circle[0]);
        let squares = (0..4_000u32).map(|i| rect(600.0 + f64::from(i % 80) * 10.0, 700.0 + f64::from(i / 80) * 10.0, 4.0, 4.0));
        core::iter::once(circle).chain(squares).collect()
    }

    #[test]
    fn a_detailed_outline_is_not_walked_for_every_contour_inside_it() {
        let paths = detailed_outline();
        for rule in [Rule::FirstPoint, Rule::Whole] {
            let mut work = 0;
            let containers = nest(&paths, &boxes(&paths), rule, &mut work, u64::MAX).unwrap();
            assert!(containers[0].is_empty());
            assert!(containers[1..].iter().all(|c| c == &[0]), "{rule:?}");
            // Walking the outline for each square reads 400,000,000 edges.
            assert!(work < 20_000_000, "{rule:?}: {work}");
        }
    }

    #[test]
    fn a_point_is_inside_by_the_even_odd_fill() {
        // A star that crosses itself, a contour with level edges, and one traced twice.
        let star = vec![(50.0, 0.0), (80.0, 95.0), (2.0, 36.0), (98.0, 36.0), (20.0, 95.0), (50.0, 0.0)];
        let steps = vec![(0.0, 0.0), (40.0, 0.0), (40.0, 20.0), (70.0, 20.0), (70.0, 60.0), (20.0, 60.0), (20.0, 40.0), (0.0, 40.0), (0.0, 0.0)];
        let twice = [rect(10.0, 10.0, 50.0, 50.0), rect(10.0, 10.0, 50.0, 50.0)].concat();
        for contour in [star, steps, twice] {
            let edges = Edges::new(&contour);
            let mut fill = BezPath::new();
            fill.move_to(contour[0]);
            contour[1..].iter().for_each(|&p| fill.line_to(p));
            let grid = (-2..=42).flat_map(|y| (-2..=42).map(move |x| (f64::from(x) * 2.5, f64::from(y) * 2.5)));
            for p in grid.chain(contour.iter().copied()) {
                let expected = fill_contains(&fill, FillRule::EvenOdd, p.into());
                assert_eq!(edges.contains(p, &mut 0), expected, "{p:?} in {contour:?}");
            }
        }
    }

    #[test]
    fn only_a_path_with_no_part_outside_is_held() {
        let u = vec![(0.0, 0.0), (10.0, 0.0), (10.0, 30.0), (20.0, 30.0), (20.0, 0.0), (30.0, 0.0), (30.0, 40.0), (0.0, 40.0), (0.0, 0.0)];
        let edges = Edges::new(&u);
        for (name, path, held) in [
            ("inside an arm", rect(2.0, 10.0, 5.0, 5.0), true),
            ("across an arm's edge", rect(5.0, 10.0, 10.0, 10.0), false),
            ("across both arms, with every corner inside", rect(5.0, 10.0, 20.0, 25.0), false),
            ("in the gap", rect(12.0, 10.0, 5.0, 5.0), false),
            ("in the gap, along an arm's edge", rect(10.0, 10.0, 5.0, 5.0), false),
            ("inside, along an arm's edge", rect(5.0, 10.0, 5.0, 5.0), true),
            ("inside, along an edge up to rounding", rect(5.0, 10.0, 5.0 + 1e-12, 5.0), true),
            ("inside, touching an edge with a corner", vec![(10.0, 12.0), (6.0, 15.0), (6.0, 9.0), (10.0, 12.0)], true),
            ("out through a corner of the outline", vec![(5.0, 25.0), (15.0, 35.0), (15.0, 25.0), (5.0, 25.0)], false),
            ("a single repeated point", vec![(5.0, 5.0); 4], false),
            ("empty", Vec::new(), false),
        ] {
            assert_eq!(edges.holds(&path, &mut 0, u64::MAX), Ok(held), "{name}");
        }
    }

    #[test]
    fn one_detailed_contour_in_another_stops_at_the_allowed_work() {
        // A triangle whose long side has 2,000 edges, and lines beside that side that never meet it.
        // The box of each line holds most of the edges.
        let mut outer: Vec<Point> = (0..=2_000u32).map(|i| (f64::from(i) * 0.05, f64::from(i) * 0.05)).collect();
        outer.extend([(100.0, 0.0), (0.0, 0.0)]);
        let mut inner: Vec<Point> = (0..400u32)
            .map(|i| {
                let shift = f64::from(i) * 0.001;
                if i % 2 == 0 { (6.0 + shift, 1.0) } else { (99.0, 93.0 - shift) }
            })
            .collect();
        inner.push(inner[0]);
        let paths = vec![outer, inner];
        let max = 10_000;
        let mut work = 0;
        assert_eq!(nest(&paths, &boxes(&paths), Rule::Whole, &mut work, max), Err(TooMuchWork));
        // At most one search of all the edges past the limit.
        assert!(work < max + 3_000, "{work}");
        // A point that is repeated counts as often as it is read.
        let paths = vec![rect(0.0, 0.0, 10.0, 10.0), vec![(5.0, 5.0); 2_000]];
        let mut work = 0;
        assert_eq!(nest(&paths, &boxes(&paths), Rule::Whole, &mut work, 1_000), Err(TooMuchWork));
        assert_eq!(work, 1_001);
    }

    #[test]
    fn nesting_stops_at_the_allowed_work() {
        let paths: Vec<_> = (0..40u32).map(|i| rect(f64::from(i), f64::from(i), 100.0 - 2.0 * f64::from(i), 100.0 - 2.0 * f64::from(i))).collect();
        let bbs = boxes(&paths);
        let mut work = 0;
        let full = nest(&paths, &bbs, Rule::FirstPoint, &mut work, u64::MAX).unwrap();
        assert_eq!(full[39], (0..39).collect::<Vec<_>>());
        assert_eq!(nest(&paths, &bbs, Rule::FirstPoint, &mut 0, work), Ok(full));
        assert_eq!(nest(&paths, &bbs, Rule::FirstPoint, &mut 0, work - 1), Err(TooMuchWork));
        // No path at all.
        assert_eq!(nest(&[], &[], Rule::Whole, &mut 0, 0), Ok(Vec::new()));
    }
}
