//! The pause rule: one pure function over a snapshot of the window tree. No X calls here.

/// An axis-aligned rectangle in root coordinates. Empty when `w <= 0` or `h <= 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// What a window above hexfire contributes to the opaque cover, in root coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opaque {
    Yes,
    No,
    Region(Vec<Rect>),
}

/// A top-level window above hexfire in the stacking order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Win {
    pub rect: Rect,
    pub class: String,
    pub depth: u8,
    pub fullscreen: bool,
    pub opaque: Opaque,
}

/// Everything `decide` needs. `dpms_on` is true when the screen is powered on (or DPMS is off).
/// `me` is hexfire's own rectangle; it is root-sized, so it also stands for the output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub me: Rect,
    pub above: Vec<Win>,
    pub dpms_on: bool,
    pub lock_class: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    None,
    DpmsOff,
    Locked,
    Fullscreen,
    Covered,
}

/// The first matching rule wins: DPMS, lock, fullscreen, covered.
pub fn decide(s: &Snapshot) -> Pause {
    if !s.dpms_on {
        return Pause::DpmsOff;
    }
    if !s.lock_class.is_empty() && s.above.iter().any(|w| w.class == s.lock_class) {
        return Pause::Locked;
    }
    if s
        .above
        .iter()
        .any(|w| w.fullscreen || (w.depth == 24 && covers(s.me, &[w.rect])))
    {
        return Pause::Fullscreen;
    }
    let opaque = opaque_rects(&s.above);
    if covers(s.me, &opaque) {
        Pause::Covered
    } else {
        Pause::None
    }
}

/// The opaque rectangles of the windows above, in stacking order.
fn opaque_rects(above: &[Win]) -> Vec<Rect> {
    let mut out = Vec::new();
    for w in above {
        match &w.opaque {
            Opaque::Yes => out.push(w.rect),
            Opaque::No => {}
            Opaque::Region(r) => out.extend_from_slice(r),
        }
    }
    out
}

/// True when the union of `opaque` contains every point of `target`. Exact for any number of
/// overlapping rectangles: the target is cut into cells by every rectangle edge inside it, and
/// each cell must lie inside one rectangle. An empty target is trivially covered.
pub fn covers(target: Rect, opaque: &[Rect]) -> bool {
    if target.w <= 0 || target.h <= 0 {
        return true;
    }
    let (tx0, ty0) = (i64::from(target.x), i64::from(target.y));
    let (tx1, ty1) = (tx0 + i64::from(target.w), ty0 + i64::from(target.h));
    let rects: Vec<[i64; 4]> = opaque
        .iter()
        .filter(|r| r.w > 0 && r.h > 0)
        .map(|r| {
            let x0 = i64::from(r.x);
            let y0 = i64::from(r.y);
            [x0, y0, x0 + i64::from(r.w), y0 + i64::from(r.h)]
        })
        .collect();
    if rects.is_empty() {
        return false;
    }
    let xs = edges(tx0, tx1, rects.iter().flat_map(|r| [r[0], r[2]]));
    let ys = edges(ty0, ty1, rects.iter().flat_map(|r| [r[1], r[3]]));
    for xw in xs.windows(2) {
        for yw in ys.windows(2) {
            let (a, b, c, d) = (xw[0], xw[1], yw[0], yw[1]);
            let inside = rects
                .iter()
                .any(|r| r[0] <= a && b <= r[2] && r[1] <= c && d <= r[3]);
            if !inside {
                return false;
            }
        }
    }
    true
}

/// Sorted, de-duplicated cut points: both ends of `[lo, hi]` plus every value clamped into it.
fn edges(lo: i64, hi: i64, vals: impl Iterator<Item = i64>) -> Vec<i64> {
    let mut v: Vec<i64> = std::iter::once(lo)
        .chain(std::iter::once(hi))
        .chain(vals.map(|e| e.clamp(lo, hi)))
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The `--argb-covers probe` test: a depth-32 window counts as opaque only if every sampled
/// pixel has alpha 255. No samples means no proof, so it is not opaque.
pub fn probe_opaque(alphas: &[u8]) -> bool {
    !alphas.is_empty() && alphas.iter().all(|&a| a == 255)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect { x: 0, y: 0, w: 1920, h: 1080 };

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    fn win(rect: Rect, class: &str, depth: u8, fullscreen: bool, opaque: Opaque) -> Win {
        Win { rect, class: class.to_string(), depth, fullscreen, opaque }
    }

    fn snap(above: Vec<Win>) -> Snapshot {
        Snapshot { me: SCREEN, above, dpms_on: true, lock_class: "i3lock".to_string() }
    }

    /// Two opaque windows (top and bottom) plus a bar, covering the whole screen.
    fn halves_and_bar(second_opaque: Opaque) -> Vec<Win> {
        vec![
            win(r(0, 0, 1920, 540), "a", 32, false, Opaque::Yes),
            win(r(0, 540, 1920, 499), "b", 32, false, second_opaque),
            win(r(0, 1039, 1920, 41), "bar", 24, false, Opaque::Yes),
        ]
    }

    #[test]
    fn lock_window_on_top_is_locked() {
        let s = snap(vec![win(SCREEN, "i3lock", 24, false, Opaque::Yes)]);
        assert_eq!(decide(&s), Pause::Locked);
    }

    #[test]
    fn two_opaque_halves_plus_bar_cover() {
        let s = snap(halves_and_bar(Opaque::Yes));
        assert_eq!(decide(&s), Pause::Covered);
    }

    #[test]
    fn same_with_one_opaque_no_is_none() {
        let s = snap(halves_and_bar(Opaque::No));
        assert_eq!(decide(&s), Pause::None);
    }

    #[test]
    fn ewmh_fullscreen_client_is_fullscreen() {
        let s = snap(vec![win(r(0, 0, 1280, 720), "app", 32, true, Opaque::No)]);
        assert_eq!(decide(&s), Pause::Fullscreen);
    }

    #[test]
    fn dpms_off_is_dpms_off() {
        let mut s = snap(vec![]);
        s.dpms_on = false;
        assert_eq!(decide(&s), Pause::DpmsOff);
    }

    #[test]
    fn one_pixel_uncovered_strip_is_none() {
        // Row 1039 is the only gap: the bar starts at 1040 and the bottom half stops at 1039.
        let above = vec![
            win(r(0, 0, 1920, 540), "a", 32, false, Opaque::Yes),
            win(r(0, 540, 1920, 499), "b", 32, false, Opaque::Yes),
            win(r(0, 1040, 1920, 40), "bar", 24, false, Opaque::Yes),
        ];
        assert_eq!(decide(&snap(above)), Pause::None);
    }

    #[test]
    fn overlapping_rectangles_cover_exactly() {
        let target = r(0, 0, 100, 100);
        // Two overlapping rectangles that together cover the target.
        assert!(covers(target, &[r(0, 0, 60, 100), r(50, 0, 50, 100)]));
        // Overlapping, but a notch at (99, 99) is left open.
        assert!(!covers(target, &[r(0, 0, 100, 99), r(0, 0, 99, 100)]));
        // Three overlapping pieces that together cover the target with no hole.
        let pinwheel = [r(0, 0, 60, 40), r(40, 0, 60, 60), r(0, 30, 100, 70)];
        assert!(covers(target, &pinwheel));
        let ring = [r(0, 0, 100, 30), r(0, 70, 100, 30), r(0, 0, 30, 100), r(70, 0, 30, 100)];
        assert!(!covers(target, &ring));
    }

    #[test]
    fn window_partly_off_screen_counts_by_its_visible_part() {
        // Off the top-left corner, still covering the whole target.
        assert!(covers(r(0, 0, 100, 100), &[r(-50, -50, 200, 200)]));
        // Hangs off the left edge; column 10..100 is not covered.
        assert!(!covers(r(0, 0, 100, 100), &[r(-50, 0, 60, 100)]));
        // Starts at x=1000 and runs off the right edge: the left part of the screen is uncovered.
        let s = snap(vec![win(r(1000, 0, 1500, 1080), "wide", 32, false, Opaque::Yes)]);
        assert_eq!(decide(&s), Pause::None);
        let s = snap(vec![win(r(-100, -100, 2200, 1300), "wide", 32, false, Opaque::Yes)]);
        assert_eq!(decide(&s), Pause::Covered);
    }

    #[test]
    fn empty_list_is_none() {
        assert!(!covers(SCREEN, &[]));
        assert_eq!(decide(&snap(vec![])), Pause::None);
    }

    #[test]
    fn first_match_wins_when_locked_and_fullscreen() {
        let s = snap(vec![
            win(SCREEN, "i3lock", 24, true, Opaque::Yes),
            win(SCREEN, "other", 32, true, Opaque::Yes),
        ]);
        assert_eq!(decide(&s), Pause::Locked);
    }

    #[test]
    fn first_match_wins_when_dpms_off_and_locked() {
        let mut s = snap(vec![win(SCREEN, "i3lock", 24, false, Opaque::Yes)]);
        s.dpms_on = false;
        assert_eq!(decide(&s), Pause::DpmsOff);
    }

    #[test]
    fn region_rectangles_cover_like_opaque_windows() {
        let s = snap(vec![win(
            SCREEN,
            "argb",
            32,
            false,
            Opaque::Region(vec![r(0, 0, 1920, 1080)]),
        )]);
        assert_eq!(decide(&s), Pause::Covered);
    }

    #[test]
    fn probe_needs_samples_and_all_opaque() {
        assert!(!probe_opaque(&[]));
        assert!(probe_opaque(&[255, 255, 255, 255, 255]));
        assert!(!probe_opaque(&[255, 255, 254, 255, 255]));
        assert!(!probe_opaque(&[0, 0, 0, 0, 0]));
    }
}
