//! Where our virtual monitors sit relative to the user's real ones.
//!
//! Pure geometry, no D-Bus, so it can be unit-tested. A virtual monitor's place is
//! remembered as a [`Placement`]: which side of the real monitors it is on and how far
//! along that edge it starts. Unlike an absolute position this survives the monitor
//! changing size (a phone rotating) and the real monitors moving when something is
//! placed to their left or above them.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    fn right(&self) -> i32 {
        self.x + self.w
    }
    fn bottom(&self) -> i32 {
        self.y + self.h
    }
    fn overlaps(&self, o: &Rect) -> bool {
        self.x < o.right() && o.x < self.right() && self.y < o.bottom() && o.y < self.bottom()
    }
}

/// The smallest rectangle that holds all of `rects`.
pub fn bounds(rects: &[Rect]) -> Option<Rect> {
    let first = rects.first()?;
    let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.right(), first.bottom());
    for r in rects {
        x0 = x0.min(r.x);
        y0 = y0.min(r.y);
        x1 = x1.max(r.right());
        y1 = y1.max(r.bottom());
    }
    Some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

/// Which edge of the real monitors a virtual monitor touches, and where along it:
/// `offset` is measured from the real block's top (Left/Right) or left (Above/Below).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub side: Side,
    pub offset: i32,
}

impl Default for Placement {
    /// To the right of the real monitors, top-aligned: where a new monitor goes.
    fn default() -> Self {
        Placement { side: Side::Right, offset: 0 }
    }
}

/// Read a placement off a layout: where `v` is relative to the real monitors' `real` block.
/// A rectangle that overlaps the block (which a valid layout cannot have) gets the default.
pub fn derive(real: Rect, v: Rect) -> Placement {
    if v.right() <= real.x {
        Placement { side: Side::Left, offset: v.y - real.y }
    } else if v.x >= real.right() {
        Placement { side: Side::Right, offset: v.y - real.y }
    } else if v.bottom() <= real.y {
        Placement { side: Side::Above, offset: v.x - real.x }
    } else if v.y >= real.bottom() {
        Placement { side: Side::Below, offset: v.x - real.x }
    } else {
        Placement::default()
    }
}

/// Top-left corner of each virtual monitor, given its `(width, height, placement)`, in the
/// same coordinates as `real`. Every monitor touches the real block along its chosen side
/// and shares at least a pixel of that edge with it (Mutter rejects monitors that only
/// meet at a corner). Monitors on the same side are pushed outward so they never overlap.
pub fn arrange(real: Rect, items: &[(i32, i32, Placement)]) -> Vec<(i32, i32)> {
    let mut placed: Vec<Rect> = Vec::new();
    let mut out = Vec::with_capacity(items.len());
    for &(w, h, p) in items {
        let (mut x, mut y) = match p.side {
            Side::Left => (real.x - w, real.y + along(p.offset, h, real.h)),
            Side::Right => (real.right(), real.y + along(p.offset, h, real.h)),
            Side::Above => (real.x + along(p.offset, w, real.w), real.y - h),
            Side::Below => (real.x + along(p.offset, w, real.w), real.bottom()),
        };
        for _ in 0..=items.len() {
            let r = Rect { x, y, w, h };
            let Some(o) = placed.iter().find(|o| o.overlaps(&r)) else { break };
            match p.side {
                Side::Left => x = o.x - w,
                Side::Right => x = o.right(),
                Side::Above => y = o.y - h,
                Side::Below => y = o.bottom(),
            }
        }
        placed.push(Rect { x, y, w, h });
        out.push((x, y));
    }
    out
}

/// Keep `offset` inside the range where a monitor `own` long still shares at least a pixel
/// of an edge `real_len` long (no clamping when there are no real monitors at all).
fn along(offset: i32, own: i32, real_len: i32) -> i32 {
    if real_len <= 0 {
        offset
    } else {
        offset.clamp(1 - own, real_len - 1)
    }
}

/// How far to move every monitor so the top-left of the whole layout is (0, 0), which is
/// what Mutter wants.
pub fn origin_shift(rects: &[Rect]) -> (i32, i32) {
    bounds(rects).map_or((0, 0), |b| (-b.x, -b.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: Rect = Rect { x: 0, y: 0, w: 2048, h: 1152 }; // 2560x1440 at 1.25
    const PHONE: (i32, i32) = (678, 1470);

    fn at(side: Side, offset: i32) -> Placement {
        Placement { side, offset }
    }
    fn one(side: Side, offset: i32, w: i32, h: i32) -> Rect {
        let (x, y) = arrange(REAL, &[(w, h, at(side, offset))])[0];
        Rect { x, y, w, h }
    }

    #[test]
    fn default_goes_right_and_top_aligned() {
        let r = one(Side::Right, 0, PHONE.0, PHONE.1);
        assert_eq!((r.x, r.y), (2048, 0));
    }

    #[test]
    fn each_side_is_flush_with_the_real_block() {
        let l = one(Side::Left, 160, 678, 1470);
        assert_eq!((l.x, l.y), (-678, 160));
        let a = one(Side::Above, 300, 678, 1470);
        assert_eq!((a.x, a.y), (300, -1470));
        let b = one(Side::Below, 300, 678, 1470);
        assert_eq!((b.x, b.y), (300, 1152));
    }

    #[test]
    fn rotating_keeps_the_side_and_offset() {
        // Portrait on the left, then landscape: still flush on the left, same offset.
        let portrait = one(Side::Left, 160, 678, 1470);
        let landscape = one(Side::Left, 160, 1470, 678);
        assert_eq!(portrait.right(), REAL.x);
        assert_eq!(landscape.right(), REAL.x);
        assert_eq!(landscape.y, portrait.y);
    }

    #[test]
    fn offsets_that_would_only_touch_a_corner_are_pulled_back() {
        // Entirely below the real block's bottom edge would meet it only at a corner.
        let r = one(Side::Left, 5000, 678, 1470);
        assert!(r.y < REAL.bottom());
        // Entirely above its top edge likewise.
        let r = one(Side::Right, -5000, 678, 1470);
        assert!(r.bottom() > REAL.y);
    }

    #[test]
    fn derive_reads_back_what_arrange_wrote() {
        for p in [at(Side::Left, 160), at(Side::Right, 0), at(Side::Right, 400), at(Side::Above, 300), at(Side::Below, 50)] {
            let (x, y) = arrange(REAL, &[(678, 1470, p)])[0];
            assert_eq!(derive(REAL, Rect { x, y, w: 678, h: 1470 }), p, "{p:?}");
        }
    }

    #[test]
    fn derive_of_an_overlapping_rect_is_the_default() {
        assert_eq!(derive(REAL, Rect { x: 100, y: 100, w: 678, h: 1470 }), Placement::default());
    }

    #[test]
    fn two_monitors_on_the_same_side_stack_outward() {
        let got = arrange(REAL, &[(678, 1470, at(Side::Left, 100)), (500, 900, at(Side::Left, 100))]);
        let (a, b) = (Rect { x: got[0].0, y: got[0].1, w: 678, h: 1470 }, Rect { x: got[1].0, y: got[1].1, w: 500, h: 900 });
        assert!(!a.overlaps(&b));
        assert_eq!(b.right(), a.x, "second one sits against the first");
    }

    #[test]
    fn right_of_everything_matches_the_old_behaviour() {
        // Two phones, both defaults: side by side starting at the real block's right edge.
        let got = arrange(REAL, &[(678, 1470, Placement::default()), (1470, 678, Placement::default())]);
        assert_eq!(got, vec![(2048, 0), (2048 + 678, 0)]);
    }

    #[test]
    fn origin_shift_makes_the_layout_start_at_zero() {
        let phone = one(Side::Left, 160, 678, 1470);
        let (dx, dy) = origin_shift(&[REAL, phone]);
        assert_eq!((dx, dy), (678, 0));
        let above = one(Side::Above, 0, 678, 1470);
        assert_eq!(origin_shift(&[REAL, above]), (0, 1470));
    }

    #[test]
    fn a_real_block_away_from_the_origin_works() {
        // After the user put a phone on the left, the real monitor sits at x = 678.
        let real = Rect { x: 678, y: 0, w: 2048, h: 1152 };
        let (x, y) = arrange(real, &[(1470, 678, at(Side::Left, 160))])[0];
        assert_eq!((x, y), (678 - 1470, 160));
    }

    #[test]
    fn an_empty_real_block_still_places_things() {
        let nothing = Rect { x: 0, y: 0, w: 0, h: 0 };
        assert_eq!(arrange(nothing, &[(678, 1470, Placement::default())]), vec![(0, 0)]);
    }
}
