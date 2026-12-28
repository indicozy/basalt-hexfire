//! Hex grid geometry (port of web/experts.js gridLayout and cellXY).

const SQ: f64 = 0.866; // row spacing of a pointy-top hex, in pitches
const GAP: f64 = 0.25; // space between two layer bands, in pitches
const HALF: f64 = 0.577; // centre to top or bottom edge, in pitches
const TAIL: f64 = 0.29; // margin under the last row, in pitches
const MAX_R: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lay {
    pub r: u32,
    pub cols: u32,
    pub pitch: f64,
    pub scroll: bool,
    pub x0: f64,
    pub height: f64,
}

fn band_height(l: u32, r: u32) -> f64 {
    l as f64 * r as f64 * SQ + (l as f64 - 1.0) * GAP + TAIL
}

fn finish(mut lay: Lay, l: u32, w: f64) -> Lay {
    let width = lay.pitch * (lay.cols as f64 + 0.5);
    lay.x0 = ((w - width) / 2.0).max(0.0);
    lay.height = lay.pitch * band_height(l, lay.r);
    lay
}

/// Pick how many rows (r) a layer takes so the grid fits W x H, or scrolls when even the best fit is under min_pitch.
pub fn grid_layout(l: u32, e: u32, w: f64, h: f64, min_pitch: f64) -> Option<Lay> {
    if !(l >= 1 && e >= 1 && w > 0.0 && h > 0.0) {
        return None;
    }
    let mut best: Option<(u32, u32, f64)> = None;
    for r in 1..=MAX_R {
        let cols = (e + r - 1) / r;
        let pw = w / (cols as f64 + 0.5);
        let ph = h / band_height(l, r);
        let s = pw.min(ph);
        if best.map_or(true, |b| s > b.2) {
            best = Some((r, cols, s));
        }
    }
    let (r, cols, s) = best?;
    if s >= min_pitch {
        return Some(finish(Lay { r, cols, pitch: s, scroll: false, x0: 0.0, height: 0.0 }, l, w));
    }
    // Too small to read: the smallest r whose cells are wide enough, and let the page scroll down.
    for r in 1..=MAX_R {
        let cols = (e + r - 1) / r;
        let pw = w / (cols as f64 + 0.5);
        if pw >= min_pitch || r == MAX_R {
            return Some(finish(Lay { r, cols, pitch: pw, scroll: true, x0: 0.0, height: 0.0 }, l, w));
        }
    }
    None
}

/// Centre of cell (layer, e) in pixels, relative to the grid's origin. None when outside the grid.
pub fn cell_xy(lay: &Lay, e_total: u32, layer: u32, e: u32) -> Option<(f64, f64)> {
    if e >= e_total {
        return None;
    }
    let row = e / lay.cols;
    let col = e % lay.cols;
    Some((
        lay.x0 + lay.pitch * (col as f64 + 0.5 * (row & 1) as f64 + 0.5),
        lay.pitch * (layer as f64 * (lay.r as f64 * SQ + GAP) + row as f64 * SQ + HALF),
    ))
}

/// Centres of all L x E cells (index layer * E + e) inside the rectangle (x, y, w, h), in pixels of the whole output.
pub fn centres(l: u32, e: u32, rect: (f64, f64, f64, f64)) -> Option<Vec<[f32; 2]>> {
    let (rx, ry, rw, rh) = rect;
    let lay = grid_layout(l, e, rw, rh, 0.0)?;
    let mut out = Vec::with_capacity((l * e) as usize);
    for layer in 0..l {
        for k in 0..e {
            let (x, y) = cell_xy(&lay, e, layer, k)?;
            out.push([(rx + x) as f32, (ry + y) as f32]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_fits_40x256_in_1900x870() {
        let lay = grid_layout(40, 256, 1900.0, 870.0, 9.0).unwrap();
        assert_eq!(lay.r, 2);
        assert_eq!(lay.cols, 128);
        assert!(lay.pitch > 10.9 && lay.pitch < 11.1, "pitch {}", lay.pitch);
        assert!(!lay.scroll);
        assert!(lay.height <= 870.0 + 1e-9, "height {}", lay.height);
    }

    #[test]
    fn grid_41x512_scrolls_with_readable_pitch() {
        let lay = grid_layout(41, 512, 1900.0, 870.0, 9.0).unwrap();
        assert_eq!(lay.r, 3);
        assert_eq!(lay.cols, 171);
        assert!(lay.scroll);
        assert!(lay.pitch >= 9.0 && lay.pitch < 11.2, "pitch {}", lay.pitch);
    }

    #[test]
    fn grid_phone_scrolls_at_least_9_px() {
        let lay = grid_layout(40, 256, 390.0, 740.0, 9.0).unwrap();
        assert_eq!(lay.r, 7);
        assert_eq!(lay.cols, 37);
        assert!(lay.scroll);
        assert!(lay.pitch >= 9.0, "pitch {}", lay.pitch);
    }

    #[test]
    fn grid_degenerate_input_is_none() {
        assert!(grid_layout(0, 256, 1900.0, 870.0, 9.0).is_none());
        assert!(grid_layout(40, 256, 0.0, 870.0, 9.0).is_none());
    }

    #[test]
    fn cell_xy_past_last_expert_is_none() {
        let lay = grid_layout(40, 256, 1900.0, 870.0, 9.0).unwrap();
        assert!(cell_xy(&lay, 256, 0, 256).is_none());
        assert!(cell_xy(&lay, 256, 0, 255).is_some());
    }

    #[test]
    fn centres_inside_and_spaced_at_2560x1440() {
        for &(l, e) in &[(40u32, 256u32), (32, 224)] {
            let rect = (0.0, 0.0, 2560.0, 1440.0);
            let pts = centres(l, e, rect).unwrap();
            assert_eq!(pts.len(), (l * e) as usize);
            let lay = grid_layout(l, e, 2560.0, 1440.0, 0.0).unwrap();
            let pitch = lay.pitch as f32;
            for p in &pts {
                assert!(p[0] >= 0.0 && p[0] <= 2560.0 && p[1] >= 0.0 && p[1] <= 1440.0, "outside {:?}", p);
            }
            let mut min_d = f32::MAX;
            for i in 0..pts.len() {
                for j in (i + 1)..pts.len() {
                    let dx = pts[i][0] - pts[j][0];
                    let dy = pts[i][1] - pts[j][1];
                    min_d = min_d.min((dx * dx + dy * dy).sqrt());
                }
            }
            assert!(min_d >= 0.99 * pitch, "{}x{}: min distance {} < 0.99 pitch {}", l, e, min_d, pitch);
        }
    }
}
