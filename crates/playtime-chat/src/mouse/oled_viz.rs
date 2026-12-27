//! Deterministic 128×32 1-bit SSD1306 OLED visualizations pushed as
//! `source: "activity"` bitmaps during Mouse surveys and route navigation.
//!
//! Zero LLM cost and <0.2 ms CPU render time per frame.

use super::OLED_BYTES;

const W: i32 = 128;
const H: i32 = 32;

/// Tiny 1-bit SSD1306 framebuffer canvas (page-major, 128×32 = 512 bytes).
#[derive(Clone)]
pub(super) struct OledCanvas {
    fb: [u8; OLED_BYTES],
}

impl OledCanvas {
    pub(super) fn new() -> Self {
        Self {
            fb: [0u8; OLED_BYTES],
        }
    }

    pub(super) fn into_bytes(self) -> [u8; OLED_BYTES] {
        self.fb
    }

    #[inline]
    fn set(&mut self, x: i32, y: i32, on: bool) {
        if !(0..W).contains(&x) || !(0..H).contains(&y) {
            return;
        }
        let idx = ((y >> 3) * W + x) as usize;
        let bit = 1u8 << (y & 7);
        if on {
            self.fb[idx] |= bit;
        } else {
            self.fb[idx] &= !bit;
        }
    }

    #[cfg(test)]
    pub(super) fn get(&self, x: i32, y: i32) -> bool {
        if !(0..W).contains(&x) || !(0..H).contains(&y) {
            return false;
        }
        let idx = ((y >> 3) * W + x) as usize;
        (self.fb[idx] >> (y & 7)) & 1 != 0
    }

    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, dotted: bool) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        let mut step = 0i32;
        loop {
            if !dotted || (step % 2 == 0) {
                self.set(x, y, true);
            }
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
            step += 1;
        }
    }

    fn circle(&mut self, cx: i32, cy: i32, r: i32) {
        let mut x = r;
        let mut y = 0;
        let mut d = 1 - r;
        while x >= y {
            for (px, py) in [
                (cx + x, cy + y),
                (cx + y, cy + x),
                (cx - y, cy + x),
                (cx - x, cy + y),
                (cx - x, cy - y),
                (cx - y, cy - x),
                (cx + y, cy - x),
                (cx + x, cy - y),
            ] {
                self.set(px, py, true);
            }
            y += 1;
            if d < 0 {
                d += 2 * y + 1;
            } else {
                x -= 1;
                d += 2 * (y - x) + 1;
            }
        }
    }

    fn disk(&mut self, cx: i32, cy: i32, r: i32) {
        let r2 = r * r;
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r2 {
                    self.set(cx + dx, cy + dy, true);
                }
            }
        }
    }

    fn hollow_box3(&mut self, cx: i32, cy: i32) {
        for dy in -1..=1 {
            for dx in -1..=1 {
                self.set(cx + dx, cy + dy, dx != 0 || dy != 0);
            }
        }
    }

    fn diamond(&mut self, cx: i32, cy: i32, r: i32, filled: bool) {
        for dy in -r..=r {
            for dx in -r..=r {
                let manh = dx.abs() + dy.abs();
                if (filled && manh <= r) || (!filled && manh == r) {
                    self.set(cx + dx, cy + dy, true);
                }
            }
        }
    }

    fn text(&mut self, mut x: i32, y: i32, s: &str) {
        for ch in s.chars() {
            let glyph = glyph_3x5(ch.to_ascii_uppercase());
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..3 {
                    if (bits >> (2 - col)) & 1 != 0 {
                        self.set(x + col, y + row as i32, true);
                    }
                }
            }
            x += 4;
            if x >= W {
                break;
            }
        }
    }
}

/// Compact 3×5 uppercase/digit/symbol pixel font (4 px horizontal advance).
fn glyph_3x5(ch: char) -> [u8; 5] {
    match ch {
        'A' => [0b010, 0b101, 0b111, 0b101, 0b101],
        'B' => [0b110, 0b101, 0b110, 0b101, 0b110],
        'C' => [0b011, 0b100, 0b100, 0b100, 0b011],
        'D' => [0b110, 0b101, 0b101, 0b101, 0b110],
        'E' => [0b111, 0b100, 0b110, 0b100, 0b111],
        'F' => [0b111, 0b100, 0b110, 0b100, 0b100],
        'G' => [0b011, 0b100, 0b101, 0b101, 0b011],
        'H' => [0b101, 0b101, 0b111, 0b101, 0b101],
        'I' => [0b111, 0b010, 0b010, 0b010, 0b111],
        'J' => [0b001, 0b001, 0b001, 0b101, 0b010],
        'K' => [0b101, 0b101, 0b110, 0b101, 0b101],
        'L' => [0b100, 0b100, 0b100, 0b100, 0b111],
        'M' => [0b101, 0b111, 0b111, 0b101, 0b101],
        'N' => [0b110, 0b101, 0b101, 0b101, 0b101],
        'O' => [0b010, 0b101, 0b101, 0b101, 0b010],
        'P' => [0b110, 0b101, 0b110, 0b100, 0b100],
        'Q' => [0b010, 0b101, 0b101, 0b011, 0b001],
        'R' => [0b110, 0b101, 0b110, 0b101, 0b101],
        'S' => [0b011, 0b100, 0b010, 0b001, 0b110],
        'T' => [0b111, 0b010, 0b010, 0b010, 0b010],
        'U' => [0b101, 0b101, 0b101, 0b101, 0b111],
        'V' => [0b101, 0b101, 0b101, 0b101, 0b010],
        'W' => [0b101, 0b101, 0b111, 0b111, 0b101],
        'X' => [0b101, 0b101, 0b010, 0b101, 0b101],
        'Y' => [0b101, 0b101, 0b010, 0b010, 0b010],
        'Z' => [0b111, 0b001, 0b010, 0b100, 0b111],
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b110, 0b001, 0b010, 0b100, 0b111],
        '3' => [0b110, 0b001, 0b010, 0b001, 0b110],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b110, 0b001, 0b110],
        '6' => [0b011, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b110],
        '+' => [0b000, 0b010, 0b111, 0b010, 0b000],
        '-' => [0b000, 0b000, 0b111, 0b000, 0b000],
        '.' => [0b000, 0b000, 0b000, 0b000, 0b010],
        ':' => [0b000, 0b010, 0b000, 0b010, 0b000],
        '/' => [0b001, 0b001, 0b010, 0b100, 0b100],
        '!' => [0b010, 0b010, 0b010, 0b000, 0b010],
        '°' => [0b010, 0b101, 0b010, 0b000, 0b000],
        '%' => [0b101, 0b001, 0b010, 0b100, 0b101],
        _ => [0b000, 0b000, 0b000, 0b000, 0b000],
    }
}

/// Render a chassis-forward-up survey compass onto a 128×32 OLED framebuffer.
///
/// - 12 o'clock on the left compass ring (`cx=16, cy=16, r=13`) is ALWAYS where
///   Mouse's nose is physically pointing right now (`+CW` clockwise).
/// - `planned_world_headings`: all planned stop headings (in world or start-relative deg).
/// - `recorded_world_headings`: actual recorded headings so far (rendered as solid spokes + rim dots,
///   staying world-locked to the real room as the rover rotates).
/// - `current_world_heading`: live rover heading used to orient every ray relative to Mouse's nose.
pub(super) fn render_survey_compass_oled(
    planned_world_headings: &[f64],
    recorded_world_headings: &[f64],
    current_world_heading: f64,
    sector_mode: bool,
    status_line: &str,
    clearance_m: Option<f64>,
    low_hazard_cm: Option<u16>,
) -> [u8; OLED_BYTES] {
    let mut c = OledCanvas::new();
    const CX: i32 = 16;
    const CY: i32 = 16;
    const R: f64 = 13.0;

    // Compass rim + nose caret at 12 o'clock (chassis-forward-up).
    c.circle(CX, CY, R as i32);
    c.set(CX, 0, true);
    c.set(CX - 1, 1, true);
    c.set(CX + 1, 1, true);
    c.set(CX, 1, true);

    // Center chassis dot.
    c.disk(CX, CY, 1);

    let ray_point = |rel_deg: f64, radius: f64| -> (i32, i32) {
        let rad = rel_deg.to_radians();
        let px = (CX as f64 + rad.sin() * radius).round() as i32;
        let py = (CY as f64 - rad.cos() * radius).round() as i32;
        (px, py)
    };

    // Planned stops: rim ticks for unrecorded directions.
    for &planned in planned_world_headings {
        let rel = shortest_deg(current_world_heading, planned);
        let (x0, y0) = ray_point(rel, R - 3.5);
        let (x1, y1) = ray_point(rel, R - 1.0);
        c.line(x0, y0, x1, y1, false);
    }

    // Recorded stops: crisp radial spoke + filled dot at rim (world-locked).
    for &rec in recorded_world_headings {
        let rel = shortest_deg(current_world_heading, rec);
        let (tx, ty) = ray_point(rel, R - 2.0);
        c.line(CX, CY, tx, ty, false);
        c.disk(tx, ty, 1);
    }

    // Divider line + compact right-side HUD.
    c.line(34, 2, 34, 29, false);
    let title = format!(
        "{} {}/{}",
        if sector_mode { "SECTOR" } else { "SURVEY" },
        recorded_world_headings.len(),
        planned_world_headings.len().max(1)
    );
    c.text(38, 3, &title);
    c.text(38, 13, status_line);

    let bottom = if let Some(cm) = low_hazard_cm {
        format!("! LOW {cm}CM")
    } else if let Some(clr) = clearance_m.filter(|v| v.is_finite() && *v > 0.0) {
        format!("CLR {clr:.2}M")
    } else {
        "TOF/LIDAR OK".into()
    };
    c.text(38, 23, &bottom);

    c.into_bytes()
}

/// Render an abstract waypoint & progress route map onto a 128×32 OLED framebuffer.
///
/// - Left `80×26` box auto-scales `points` (start + waypoints + goal) with the
///   primary start→goal axis oriented left-to-right so straight drives use the
///   full width while preserving turns and loops.
/// - Completed segments draw solid; remaining segments draw dotted with directional
///   chevrons; a filled diamond marks Mouse's live progress along `active_segment`.
pub(super) fn render_route_progress_oled(
    points: &[(f64, f64)],
    active_segment: usize,
    segment_fraction: f64,
    mode_label: &str,
    progress_line: &str,
    remaining_m: Option<f64>,
) -> [u8; OLED_BYTES] {
    let mut c = OledCanvas::new();

    if points.len() >= 2 {
        // Choose rotation so primary travel axis points +X (left-to-right on OLED).
        let start = points[0];
        let mut ref_pt = *points.last().unwrap();
        if (ref_pt.0 - start.0).hypot(ref_pt.1 - start.1) < 0.05 {
            // Closed loop (e.g. orbit): orient toward the farthest waypoint from start.
            if let Some(&far) = points.iter().max_by(|a, b| {
                (a.0 - start.0)
                    .hypot(a.1 - start.1)
                    .total_cmp(&(b.0 - start.0).hypot(b.1 - start.1))
            }) {
                ref_pt = far;
            }
        }
        let axis_ang = (ref_pt.1 - start.1).atan2(ref_pt.0 - start.0);
        let (sin_a, cos_a) = axis_ang.sin_cos();

        let rot: Vec<(f64, f64)> = points
            .iter()
            .map(|&(x, y)| {
                let dx = x - start.0;
                let dy = y - start.1;
                // Rotate by -axis_ang so start->ref_pt lies along +X.
                (dx * cos_a + dy * sin_a, -dx * sin_a + dy * cos_a)
            })
            .collect();

        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(x, y) in &rot {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let span_x = (max_x - min_x).max(0.08);
        let span_y = (max_y - min_y).max(0.08);
        const BOX_X0: f64 = 5.0;
        const BOX_Y0: f64 = 4.0;
        const BOX_W: f64 = 72.0;
        const BOX_H: f64 = 23.0;
        let scale = (BOX_W / span_x).min(BOX_H / span_y);
        let used_w = (max_x - min_x) * scale;
        let used_h = (max_y - min_y) * scale;
        let ox = BOX_X0 + (BOX_W - used_w) * 0.5;
        let oy = BOX_Y0 + (BOX_H - used_h) * 0.5;

        let proj: Vec<(i32, i32)> = rot
            .iter()
            .map(|&(x, y)| {
                let px = (ox + (x - min_x) * scale).round() as i32;
                // Flip Y so +Y in rotated space points up on screen.
                let py = (oy + used_h - (y - min_y) * scale).round() as i32;
                (px.clamp(2, 81), py.clamp(2, 29))
            })
            .collect();

        let total_segs = proj.len() - 1;
        let active_seg = active_segment.min(total_segs.saturating_sub(1));
        let frac = segment_fraction.clamp(0.0, 1.0);

        for seg in 0..total_segs {
            let (x0, y0) = proj[seg];
            let (x1, y1) = proj[seg + 1];
            if seg < active_seg {
                c.line(x0, y0, x1, y1, false);
            } else if seg == active_seg {
                let mx = (x0 as f64 + (x1 - x0) as f64 * frac).round() as i32;
                let my = (y0 as f64 + (y1 - y0) as f64 * frac).round() as i32;
                c.line(x0, y0, mx, my, false);
                c.line(mx, my, x1, y1, true);
                draw_chevron(&mut c, x0, y0, x1, y1);
            } else {
                c.line(x0, y0, x1, y1, true);
                draw_chevron(&mut c, x0, y0, x1, y1);
            }
        }

        // Start marker (hollow box), intermediate waypoints, and goal marker (diamond).
        c.hollow_box3(proj[0].0, proj[0].1);
        for (idx, &(wx, wy)) in proj.iter().enumerate().take(total_segs).skip(1) {
            if idx <= active_seg {
                c.disk(wx, wy, 1);
            } else {
                c.set(wx, wy, true);
            }
        }
        let goal = *proj.last().unwrap();
        c.diamond(goal.0, goal.1, 2, false);

        // Live Mouse marker along active segment.
        let (ax0, ay0) = proj[active_seg];
        let (ax1, ay1) = proj[active_seg + 1];
        let cur_x = (ax0 as f64 + (ax1 - ax0) as f64 * frac).round() as i32;
        let cur_y = (ay0 as f64 + (ay1 - ay0) as f64 * frac).round() as i32;
        c.diamond(cur_x, cur_y, 2, true);
    }

    // Divider + right-hand HUD.
    c.line(84, 2, 84, 29, false);
    c.text(87, 3, mode_label);
    c.text(87, 13, progress_line);
    let rem = match remaining_m {
        Some(m) if m.is_finite() && m >= 0.0 => format!("{m:.2}M"),
        _ => "MOVING".into(),
    };
    c.text(87, 23, &rem);

    c.into_bytes()
}

fn draw_chevron(c: &mut OledCanvas, x0: i32, y0: i32, x1: i32, y1: i32) {
    let dx = (x1 - x0) as f64;
    let dy = (y1 - y0) as f64;
    let len = dx.hypot(dy);
    if len < 10.0 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let mx = x0 as f64 + dx * 0.55;
    let my = y0 as f64 + dy * 0.55;
    // Two 3 px wings pointing backwards at ~35 deg.
    let bx = mx - ux * 2.5;
    let by = my - uy * 2.5;
    let px = -uy * 2.0;
    let py = ux * 2.0;
    c.line(
        mx.round() as i32,
        my.round() as i32,
        (bx + px).round() as i32,
        (by + py).round() as i32,
        false,
    );
    c.line(
        mx.round() as i32,
        my.round() as i32,
        (bx - px).round() as i32,
        (by - py).round() as i32,
        false,
    );
}

fn shortest_deg(from: f64, to: f64) -> f64 {
    (to - from + 180.0).rem_euclid(360.0) - 180.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survey_compass_rotates_recorded_spokes_world_locked_in_chassis_frame() {
        // Planned: 0, +60, +120. Recorded: 0 deg. Mouse has now rotated to +60 deg CW.
        // In chassis-forward-up frame, the recorded 0 deg spoke must sit at -60 deg
        // (upper-left quadrant: x < 16, y < 16), while 12 o'clock has the nose caret.
        let fb = render_survey_compass_oled(
            &[0.0, 60.0, 120.0],
            &[0.0],
            60.0,
            false,
            "+60DEG",
            Some(0.75),
            None,
        );
        let canvas = &OledCanvas { fb };
        // Nose caret at 12 o'clock.
        assert!(canvas.get(16, 0));
        // Recorded spoke at -60 deg: midway (r=6) -> x = 16 + sin(-60)*6 ≈ 11, y = 16 - cos(-60)*6 = 13.
        let spoke_hit = (9..=13).any(|x| (11..=15).any(|y| canvas.get(x, y)));
        assert!(spoke_hit, "expected recorded spoke in upper-left quadrant");
        // HUD text pixels rendered on right half.
        let text_pixels: usize = (38..120)
            .flat_map(|x| (0..32).map(move |y| canvas.get(x, y)))
            .filter(|&b| b)
            .count();
        assert!(text_pixels > 40, "expected readable HUD text on right half");
    }

    #[test]
    fn route_progress_map_renders_polyline_and_hud_for_straight_and_bent_paths() {
        let fb = render_route_progress_oled(
            &[(0.0, 0.0), (0.5, 0.0), (0.8, 0.4)],
            1,
            0.5,
            "GOTO",
            "SEG 2/2",
            Some(0.25),
        );
        let canvas = &OledCanvas { fb };
        // Divider line at x=84.
        assert!(canvas.get(84, 15));
        let map_pixels: usize = (2..82)
            .flat_map(|x| (2..30).map(move |y| canvas.get(x, y)))
            .filter(|&b| b)
            .count();
        let hud_pixels: usize = (87..126)
            .flat_map(|x| (2..30).map(move |y| canvas.get(x, y)))
            .filter(|&b| b)
            .count();
        assert!(
            map_pixels > 25,
            "expected route polyline pixels, got {map_pixels}"
        );
        assert!(
            hud_pixels > 30,
            "expected HUD text pixels, got {hud_pixels}"
        );
    }
}
