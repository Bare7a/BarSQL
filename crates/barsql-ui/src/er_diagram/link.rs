// The lines between boxes, the same in every diagram: their curve, what ends them and how they're painted.
use gpui_kit::component::Theme;
use gpui_kit::{Bounds, Hsla, PathBuilder, Pixels, Window, point, px};

use super::layout::Spot;
use super::zoom::Rect;
use crate::theme;

// What a line has where it meets a box. Lit, a One is an arrowhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    None,
    // A crow's foot, for a foreign key's many rows.
    Many,
    // A bar, for the one row it references.
    One,
    // Where a graph's rows go.
    Arrow,
}

// A line between two boxes, which leaves each along its way out, a unit step away from the box. It runs straight
// through the mark at either end, and curves between: `curve` is that part's start, controls and end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Link {
    pub from: Spot,
    pub to: Spot,
    pub curve: [Spot; 4],
    pub out: (Spot, Spot),
    pub marks: (Mark, Mark),
}

// A crow's foot and an arrowhead are FOOT long, and they and a bar HALF wide either side of the line.
const FOOT: f32 = 0.692;
const HALF: f32 = 0.346;
const BAR: f32 = 0.462;

impl Link {
    // `reach` says how far the curve runs out of each straight part, given how far apart those are.
    pub fn new(from: (Spot, Spot), to: (Spot, Spot), marks: (Mark, Mark), reach: impl FnOnce(f32) -> f32) -> Self {
        let ((a, a_out), (b, b_out)) = (from, to);
        let apart = |a: Spot, b: Spot| ((b.0 - a.0) * a_out.0 + (b.1 - a.1) * a_out.1).abs();
        // Ends that face each other share the gap, so a mark takes a third of it at most.
        let facing = a_out.0 == -b_out.0 && a_out.1 == -b_out.1;
        let straight = |mark: Mark| match mark {
            Mark::None => 0.,
            _ if facing => FOOT.min(apart(a, b) / 3.),
            _ => FOOT,
        };
        let (start, end) = (along(a, a_out, straight(marks.0)), along(b, b_out, straight(marks.1)));
        let reach = reach(apart(start, end));
        let curve = [start, along(start, a_out, reach), along(end, b_out, reach), end];
        Self { from: a, to: b, curve, out: (a_out, b_out), marks }
    }

    // Room for it, its marks and its stroke at any zoom: a curve stays inside its control points.
    pub fn rect(&self) -> Rect {
        let spots = [self.from, self.to].into_iter().chain(self.curve);
        let grow = FOOT + 1.;
        spots.fold(Rect { left: f32::MAX, top: f32::MAX, right: f32::MIN, bottom: f32::MIN }, |r, (x, y)| Rect {
            left: r.left.min(x - grow),
            top: r.top.min(y - grow),
            right: r.right.max(x + grow),
            bottom: r.bottom.max(y + grow),
        })
    }

    pub fn middle(&self) -> Spot {
        let [a, b, c, d] = self.curve;
        ((a.0 + 3. * b.0 + 3. * c.0 + d.0) / 8., (a.1 + 3. * b.1 + 3. * c.1 + d.1) / 8.)
    }

    // The strokes and the filled triangles that end it.
    pub fn ends(&self, lit: bool) -> (Vec<(Spot, Spot)>, Vec<[Spot; 3]>) {
        let (mut strokes, mut heads) = (vec![], vec![]);
        for (at, out, mark) in [(self.from, self.out.0, self.marks.0), (self.to, self.out.1, self.marks.1)] {
            match mark {
                Mark::None => {}
                Mark::Many => strokes.extend(prongs(at, out)),
                Mark::One if !lit => strokes.push(bar(at, out)),
                Mark::One | Mark::Arrow => heads.push(head(at, out)),
            }
        }
        (strokes, heads)
    }
}

// How far a curve runs out, for straight parts `distance` rems apart along its way out.
pub fn reach(distance: f32) -> f32 {
    distance * 0.75
}

fn along(at: Spot, out: Spot, by: f32) -> Spot {
    (at.0 + out.0 * by, at.1 + out.1 * by)
}

fn across(out: Spot) -> Spot {
    (-out.1, out.0)
}

// Three prongs that meet a foot out from the box and spread along its side.
fn prongs(at: Spot, out: Spot) -> [(Spot, Spot); 3] {
    let meet = along(at, out, FOOT);
    [-HALF, 0., HALF].map(|by| (meet, along(at, across(out), by)))
}

fn bar(at: Spot, out: Spot) -> (Spot, Spot) {
    let middle = along(at, out, BAR);
    (along(middle, across(out), -HALF), along(middle, across(out), HALF))
}

// Its tip on the box, pointing in.
fn head(at: Spot, out: Spot) -> [Spot; 3] {
    let back = along(at, out, FOOT);
    [at, along(back, across(out), -HALF), along(back, across(out), HALF)]
}

// The muted lines at `strength`, opaque so where a line and its ends overlap doesn't show.
pub fn color(theme: &Theme, strength: f32) -> Hsla {
    theme::opaque(theme.background).blend(theme.muted_foreground.opacity(strength))
}

// Lit, a line is wider and its One end an arrowhead.
pub fn paint(link: &Link, color: Hsla, lit: bool, bounds: Bounds<Pixels>, window: &mut Window) {
    let rem = window.rem_size();
    let at = |(x, y): Spot| point(bounds.left() + rem * x, bounds.top() + rem * y);
    let [start, c1, c2, end] = link.curve;
    let mut line = PathBuilder::stroke(if lit { px(2.) } else { px(1.5) });
    line.move_to(at(link.from));
    line.line_to(at(start));
    line.cubic_bezier_to(at(end), at(c1), at(c2));
    line.line_to(at(link.to));
    let (strokes, heads) = link.ends(lit);
    for (start, end) in strokes {
        line.move_to(at(start));
        line.line_to(at(end));
    }
    if let Ok(line) = line.build() {
        window.paint_path(line, color);
    }
    for [tip, left, right] in heads {
        let mut head = PathBuilder::fill();
        head.move_to(at(tip));
        head.line_to(at(left));
        head.line_to(at(right));
        head.close();
        if let Ok(head) = head.build() {
            window.paint_path(head, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FOOT, Link, Mark};

    // A head points into its box, and a foot spreads along the box's side, whichever way the line leaves.
    #[test]
    fn ends_point_at_their_box_whichever_way_it_leaves() {
        for out in [(1., 0.), (-1., 0.), (0., 1.), (0., -1.)] {
            let link = Link::new(((0., 0.), out), ((10., 10.), out), (Mark::Many, Mark::Arrow), |_| 1.);
            let (strokes, heads) = link.ends(false);
            assert_eq!(strokes.len(), 3, "three prongs");
            let back = heads[0][1];
            assert!((back.0 - 10.) * out.0 + (back.1 - 10.) * out.1 > 0., "the head's back is outside its box");
            for (meet, foot) in strokes {
                assert!(meet.0 * out.0 + meet.1 * out.1 > 0. && foot.0 * out.0 + foot.1 * out.1 == 0., "{out:?}");
            }
        }
        let bar = Link::new(((0., 0.), (1., 0.)), ((5., 0.), (-1., 0.)), (Mark::None, Mark::One), |_| 1.);
        assert_eq!((bar.ends(false).0.len(), bar.ends(true).1.len()), (1, 1), "a bar, or lit an arrowhead");
    }

    // Culling by its room never drops a part that draws: the marks and the curve's furthest point lie inside it.
    #[test]
    fn a_links_room_holds_its_marks_and_curve() {
        let link = Link::new(((0., 0.), (1., 0.)), ((10., 5.), (-1., 0.)), (Mark::Many, Mark::One), |d| d * 0.75);
        let room = link.rect();
        let (strokes, heads) = link.ends(true);
        let spots = strokes.iter().flat_map(|(a, b)| [*a, *b]).chain(heads.iter().flatten().copied());
        for (x, y) in spots.chain([link.middle()]) {
            assert!(room.left < x && x < room.right && room.top < y && y < room.bottom, "{x}, {y} outside {room:?}");
        }
    }

    // The curve meets a mark where its prongs meet or its head's back is, so the line runs through the middle.
    #[test]
    fn a_marked_end_runs_straight_through_its_mark() {
        let link = Link::new(((0., 3.), (0., -1.)), ((20., 0.), (0., 1.)), (Mark::None, Mark::Arrow), |_| 1.);
        let [tip, left, right] = link.ends(false).1[0];
        let back = ((left.0 + right.0) / 2., (left.1 + right.1) / 2.);
        assert_eq!((tip, link.curve[3]), ((20., 0.), back), "the curve stops at the head's back, in its middle");
        assert_eq!(link.curve[0], (0., 3.), "no mark, nothing straight");
        let er = Link::new(((0., 0.), (1., 0.)), ((10., 5.), (-1., 0.)), (Mark::Many, Mark::One), |_| 1.);
        assert_eq!((er.curve[0], er.curve[3]), ((FOOT, 0.), (10. - FOOT, 5.)), "a foot and a bar each get theirs");
        let close = Link::new(((0., 0.), (1., 0.)), ((1.5, 0.), (-1., 0.)), (Mark::Many, Mark::One), |_| 0.);
        assert!(close.curve[0].0 < close.curve[3].0, "close boxes' straight parts don't cross");
    }
}
