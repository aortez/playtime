//! Small image-only refinement for two approximate bottom corners in a
//! 480×320 simulator frame. No object colours, dimensions or scene queries.
use tiny_skia::Pixmap;

type Pixel = [f64; 2];
type Rgb = [f64; 3];

fn contrast(a: Rgb, b: Rgb) -> f64 {
    (a[0] - b[0]).abs() + (a[1] - b[1]).abs() + (a[2] - b[2]).abs()
}

fn patch(image: &Pixmap, x: i32, y: i32) -> Rgb {
    let mut sum = [0.; 3];
    for row in y..y + 3 {
        for col in x..x + 3 {
            let i = (row as usize * image.width() as usize + col as usize) * 4;
            for (total, &v) in sum.iter_mut().zip(&image.data()[i..i + 3]) {
                *total += v as f64;
            }
        }
    }
    sum.map(|v| v / 9.)
}

// The upper inside quadrant belongs to the face. Its bottom and side
// boundaries should both stand out. The two patches below should agree.
fn corner(image: &Pixmap, [x, y]: Pixel, left: bool) -> Option<Pixel> {
    const WINDOW: i32 = 28;
    let (cx, cy) = (x.round() as i32, y.round() as i32);
    let mut best = None;
    let mut best_score = 90.;
    for j in (cy - WINDOW).max(3)..=(cy + WINDOW).min(image.height() as i32 - 3) {
        for i in (cx - WINDOW).max(3)..=(cx + WINDOW).min(image.width() as i32 - 3) {
            let (inner, outer) = if left { (i, i - 3) } else { (i - 3, i) };
            let face = patch(image, inner, j - 3);
            let floor = patch(image, inner, j);
            let edge = contrast(face, floor);
            if edge <= best_score {
                continue;
            }
            let side = patch(image, outer, j - 3);
            let noise = contrast(floor, patch(image, outer, j));
            let shift = (x - i as f64).hypot(y - j as f64);
            let score = edge.min(contrast(face, side)) - noise - shift;
            if score > best_score {
                best_score = score;
                best = Some([i as f64, j as f64]);
            }
        }
    }
    best
}

/// Require support along the whole edge. Two unrelated strong corners
/// or part of an edge clipped by the frame are insufficient.
pub(super) fn refine_edge(image: &Pixmap, a: Pixel, b: Pixel) -> Option<[Pixel; 2]> {
    let left = a[0] < b[0];
    let u = corner(image, a, left)?;
    let v = corner(image, b, !left)?;
    let dx = v[0] - u[0];
    let dy = v[1] - u[1];
    if (dx > 0.) != left || dx.abs() < 24. || dy.abs() > dx.abs() / 2. {
        return None;
    }
    let supported = (1..10)
        .filter(|&k| {
            let t = k as f64 / 10.;
            let x = (u[0] + t * dx).round() as i32;
            let y = (u[1] + t * dy).round() as i32;
            contrast(patch(image, x - 1, y - 3), patch(image, x - 1, y)) >= 90.
        })
        .count();
    (supported >= 8).then_some([u, v])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_two_corners_and_a_shared_edge_in_either_order() {
        let mut image = Pixmap::new(160, 110).unwrap();
        image.fill(tiny_skia::Color::WHITE);
        let (a, b) = ([43., 90.], [120., 84.]);
        assert!(refine_edge(&image, a, b).is_none());
        let paint = |img: &mut Pixmap, lo: usize, hi: usize| {
            for y in 16..80 {
                for x in lo..hi {
                    let i = (y * 160 + x) * 4;
                    img.data_mut()[i..i + 3].copy_from_slice(&[28, 108, 163]);
                }
            }
        };
        paint(&mut image, 30, 54);
        paint(&mut image, 106, 130);
        assert!(refine_edge(&image, a, b).is_none());
        paint(&mut image, 54, 106);
        assert_eq!(refine_edge(&image, a, b), Some([[30., 80.], [130., 80.]]));
        assert_eq!(refine_edge(&image, b, a), Some([[130., 80.], [30., 80.]]));
    }
}
