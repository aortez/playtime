//! Deterministic 104×104 16-color (RGB565 palette) canvas visualizations and
//! sketch quantization for the Waveshare RP2040-Touch-LCD-1.69 console (`mouse-console-0.3`).
//!
//! Renders full-color forward-up occupancy + route navigation maps, world-locked
//! survey compass + room maps, and 16-color median-cut quantized `/scratch` sketches
//! at zero LLM cost and < 1 ms CPU time per frame.

use std::collections::HashMap;
use std::io::Cursor;

use base64::Engine as _;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
use serde_json::{Value, json};

use super::landmarks::{FREE, MapPose, OCCUPIED, Point, SpatialMap};

pub(super) const CANVAS_W: usize = 104;
pub(super) const CANVAS_H: usize = 104;
pub(super) const CANVAS_PALETTE_COLORS: usize = 16;
pub(super) const CANVAS_BYTES: usize = (CANVAS_W * CANVAS_H) / 2;
pub(super) const CANVAS_TITLE_MAX_CHARS: usize = 23;
pub(super) const CANVAS_SUBTITLE_MAX_CHARS: usize = 27;

pub(super) fn sanitize_console_ascii(raw: &str, max_len: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// High-contrast 16-color RGB565 map & survey palette tailored for the 1.69" IPS display.
pub(super) const MAP_PALETTE_RGB565: [u16; CANVAS_PALETTE_COLORS] = [
    rgb565(10, 14, 24),    //  0: unknown / deep space navy
    rgb565(28, 38, 59),    //  1: known free floor
    rgb565(42, 58, 86),    //  2: subtle grid / range rings
    rgb565(56, 232, 255),  //  3: LiDAR occupied walls (crisp cyan)
    rgb565(168, 244, 255), //  4: compass rim / wall highlight
    rgb565(64, 224, 136),  //  5: completed trail / recorded survey rays (green)
    rgb565(140, 255, 152), //  6: active progress / recorded rim dots (lime)
    rgb565(75, 139, 255),  //  7: planned upcoming route (electric blue)
    rgb565(255, 212, 59),  //  8: Mouse heading arrow / nose caret (gold)
    rgb565(255, 158, 44),  //  9: ToF low obstacles / planned survey ticks (amber)
    rgb565(255, 68, 85),   // 10: tactile bumps / keep-out / goal target (red)
    rgb565(192, 132, 252), // 11: recorded landmarks (lavender)
    rgb565(245, 250, 255), // 12: pure white core / highlight
    rgb565(122, 143, 168), // 13: start marker / muted steel
    rgb565(18, 78, 91),    // 14: swept survey sector wash (deep teal)
    rgb565(255, 107, 168), // 15: goal halo / accent pink
];

const COL_FLOOR: u8 = 1;
const COL_GRID: u8 = 2;
const COL_WALL: u8 = 3;
const COL_RIM: u8 = 4;
const COL_DONE: u8 = 5;
const COL_LIME: u8 = 6;
const COL_PLAN: u8 = 7;
const COL_MOUSE: u8 = 8;
const COL_AMBER: u8 = 9;
const COL_RED: u8 = 10;
const COL_LANDMARK: u8 = 11;
const COL_WHITE: u8 = 12;
const COL_MUTED: u8 = 13;
const COL_TEAL: u8 = 14;
const COL_PINK: u8 = 15;

pub(super) const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    (((r as u16) & 0xF8) << 8) | (((g as u16) & 0xFC) << 3) | ((b as u16) >> 3)
}

fn rgb565_to_rgb888(c: u16) -> [u8; 3] {
    let r5 = ((c >> 11) & 0x1F) as u8;
    let g6 = ((c >> 5) & 0x3F) as u8;
    let b5 = (c & 0x1F) as u8;
    [
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    ]
}

/// Complete 104×104 16-color frame ready to push to `POST /console` (`canvas` field).
#[derive(Clone, Debug)]
pub(super) struct ConsoleCanvasFrame {
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) palette_rgb565: [u16; CANVAS_PALETTE_COLORS],
    pub(super) packed_pixels: [u8; CANVAS_BYTES],
}

impl ConsoleCanvasFrame {
    pub(super) fn canvas_object(&self, show: bool, ttl_s: f64, source: &str) -> Value {
        let rle = super::encode_packbits_rle(&self.packed_pixels);
        let rle_b64 = base64::engine::general_purpose::STANDARD.encode(&rle);
        json!({
            "title": self.title,
            "subtitle": self.subtitle,
            "palette_rgb565": self.palette_rgb565.to_vec(),
            "pixels_rle_b64": rle_b64,
            "show": show,
            "ttl_s": ttl_s,
            "source": source,
        })
    }

    pub(super) fn to_console_payload(&self, show: bool, ttl_s: f64, source: &str) -> Value {
        json!({
            "canvas": self.canvas_object(show, ttl_s, source),
        })
    }

    /// Render a crisp 2× (`208×208`) RGB8 preview PNG matching the 1.69" console viewport.
    pub(super) fn render_preview_png(&self) -> Result<Vec<u8>, String> {
        let out_w = (CANVAS_W * 2) as u32;
        let out_h = (CANVAS_H * 2) as u32;
        let mut rgb = vec![0u8; (out_w * out_h * 3) as usize];
        let pal_rgb: [[u8; 3]; CANVAS_PALETTE_COLORS] =
            std::array::from_fn(|i| rgb565_to_rgb888(self.palette_rgb565[i]));
        let row_bytes = CANVAS_W / 2;
        for sy in 0..CANVAS_H {
            for bx in 0..row_bytes {
                let byte = self.packed_pixels[sy * row_bytes + bx];
                let c0 = pal_rgb[((byte >> 4) & 0x0F) as usize];
                let c1 = pal_rgb[(byte & 0x0F) as usize];
                let sx0 = bx * 2;
                let sx1 = sx0 + 1;
                for dy in 0..2 {
                    let py = sy * 2 + dy;
                    for dx in 0..2 {
                        let o0 = (py * out_w as usize + sx0 * 2 + dx) * 3;
                        rgb[o0..o0 + 3].copy_from_slice(&c0);
                        let o1 = (py * out_w as usize + sx1 * 2 + dx) * 3;
                        rgb[o1..o1 + 3].copy_from_slice(&c1);
                    }
                }
            }
        }
        let mut png = Vec::new();
        PngEncoder::new(Cursor::new(&mut png))
            .write_image(&rgb, out_w, out_h, ColorType::Rgb8.into())
            .map_err(|e| format!("failed to encode console preview PNG: {e}"))?;
        Ok(png)
    }
}

struct IndexedCanvas {
    px: [u8; CANVAS_W * CANVAS_H],
    palette: [u16; CANVAS_PALETTE_COLORS],
}

impl IndexedCanvas {
    fn new(palette: [u16; CANVAS_PALETTE_COLORS]) -> Self {
        Self {
            px: [0u8; CANVAS_W * CANVAS_H],
            palette,
        }
    }

    #[inline]
    fn set(&mut self, x: i32, y: i32, col: u8) {
        if (0..CANVAS_W as i32).contains(&x) && (0..CANVAS_H as i32).contains(&y) {
            self.px[(y as usize) * CANVAS_W + (x as usize)] = col & 0x0F;
        }
    }

    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u8, dashed: bool) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        let mut step = 0i32;
        loop {
            if !dashed || ((step / 2) % 2 == 0) {
                self.set(x, y, col);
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

    fn thick_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u8, dashed: bool) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        let mut step = 0i32;
        loop {
            if !dashed || ((step / 3) % 2 == 0) {
                self.set(x, y, col);
                self.set(x + 1, y, col);
                self.set(x, y + 1, col);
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

    fn circle(&mut self, cx: i32, cy: i32, r: i32, col: u8) {
        if r <= 0 {
            self.set(cx, cy, col);
            return;
        }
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
                self.set(px, py, col);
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

    fn disk(&mut self, cx: i32, cy: i32, r: i32, col: u8) {
        let r2 = r * r;
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r2 {
                    self.set(cx + dx, cy + dy, col);
                }
            }
        }
    }

    fn diamond(&mut self, cx: i32, cy: i32, r: i32, col: u8, filled: bool) {
        for dy in -r..=r {
            for dx in -r..=r {
                let manh = dx.abs() + dy.abs();
                if (filled && manh <= r) || (!filled && manh == r) {
                    self.set(cx + dx, cy + dy, col);
                }
            }
        }
    }

    fn draw_mouse_arrow_up(&mut self, cx: i32, cy: i32) {
        // Bold forward-up (12 o'clock) chevron pointing straight up.
        for dy in -5_i32..=3 {
            let half_w: i32 = match dy {
                -5 => 0,
                -4 => 1,
                -3 => 2,
                -2 => 3,
                -1 => 4,
                0 => 4,
                1 => 3,
                2 => 2,
                _ => 0,
            };
            for dx in -half_w..=half_w {
                // Carve subtle tail notch at bottom center for crisp chevron silhouette.
                if dy >= 2 && dx.abs() <= 1 {
                    continue;
                }
                self.set(cx + dx, cy + dy, COL_MOUSE);
            }
        }
        // Bright white nose highlight & center dot.
        self.set(cx, cy - 4, COL_WHITE);
        self.set(cx, cy - 1, COL_WHITE);
    }

    fn draw_mouse_arrow_angle(&mut self, cx: i32, cy: i32, rel_deg_cw_from_up: f64) {
        let rad = rel_deg_cw_from_up.to_radians();
        let (s, c) = rad.sin_cos();
        // Forward vector in screen coords: (+sin, -cos); right vector: (+cos, +sin).
        let rot = |fwd: f64, right: f64| -> (i32, i32) {
            (
                (cx as f64 + fwd * s + right * c).round() as i32,
                (cy as f64 - fwd * c + right * s).round() as i32,
            )
        };
        let tip = rot(5.5, 0.0);
        let left = rot(-3.5, -4.0);
        let right = rot(-3.5, 4.0);
        let tail = rot(-1.2, 0.0);
        self.disk(cx, cy, 2, COL_MOUSE);
        self.line(tip.0, tip.1, left.0, left.1, COL_MOUSE, false);
        self.line(tip.0, tip.1, right.0, right.1, COL_MOUSE, false);
        self.line(left.0, left.1, tail.0, tail.1, COL_MOUSE, false);
        self.line(right.0, right.1, tail.0, tail.1, COL_MOUSE, false);
        self.line(cx, cy, tip.0, tip.1, COL_WHITE, false);
    }

    fn into_frame(
        self,
        title: impl Into<String>,
        subtitle: impl Into<String>,
    ) -> ConsoleCanvasFrame {
        let mut packed = [0u8; CANVAS_BYTES];
        let row_bytes = CANVAS_W / 2;
        for y in 0..CANVAS_H {
            for bx in 0..row_bytes {
                let hi = self.px[y * CANVAS_W + bx * 2] & 0x0F;
                let lo = self.px[y * CANVAS_W + bx * 2 + 1] & 0x0F;
                packed[y * row_bytes + bx] = (hi << 4) | lo;
            }
        }
        let clean_title = sanitize_console_ascii(&title.into(), CANVAS_TITLE_MAX_CHARS);
        let clean_sub = sanitize_console_ascii(&subtitle.into(), CANVAS_SUBTITLE_MAX_CHARS);
        ConsoleCanvasFrame {
            title: clean_title,
            subtitle: clean_sub,
            palette_rgb565: self.palette,
            packed_pixels: packed,
        }
    }
}

/// Transform world point `p` into forward-up rover-local meters `(right_m, forward_m)`
/// relative to `origin_pose` (so +right goes right on screen, +forward goes up on screen).
fn world_to_forward_up(origin: MapPose, p: Point) -> (f64, f64) {
    let (fwd, right) = origin.local(p);
    (right, fwd)
}

/// Render occupancy grid cells, landmarks, low ToF obstacles, and tactile bumps onto `canvas`
/// in forward-up frame centered on `origin`, using scale `px_per_m` and screen center `(cx, cy)`.
fn draw_scene_backdrop(
    canvas: &mut IndexedCanvas,
    scene: &SpatialMap,
    origin: MapPose,
    cx: f64,
    cy: f64,
    px_per_m: f64,
) {
    let to_px = |p: Point| -> (i32, i32) {
        let (rx, fy) = world_to_forward_up(origin, p);
        (
            (cx + rx * px_per_m).round() as i32,
            (cy - fy * px_per_m).round() as i32,
        )
    };

    // 1. Inverse-map each screen pixel to the occupancy grid so rotated forward-up maps have
    //    zero aliasing holes, then stamp occupied walls with a 1 px crisp thickness pass.
    let heading_rad = origin.heading_deg.to_radians();
    let (sin_h, cos_h) = heading_rad.sin_cos();
    let inv_scale = 1.0 / px_per_m.max(1e-6);

    for py in 0..CANVAS_H as i32 {
        let fy = (cy - py as f64) * inv_scale;
        for px in 0..CANVAS_W as i32 {
            let rx = (px as f64 - cx) * inv_scale;
            let wx = origin.position.x_m + fy * sin_h + rx * cos_h;
            let wy = origin.position.y_m + fy * cos_h - rx * sin_h;
            let col_f = ((wx - scene.min_x_m) / scene.cell_m).floor();
            let row_f = ((wy - scene.min_y_m) / scene.cell_m).floor();
            if col_f >= 0.0
                && row_f >= 0.0
                && (col_f as usize) < scene.cols
                && (row_f as usize) < scene.rows
            {
                let v = scene.cells[(row_f as usize) * scene.cols + (col_f as usize)];
                if v == FREE {
                    canvas.set(px, py, COL_FLOOR);
                } else if v == OCCUPIED {
                    canvas.set(px, py, COL_WALL);
                }
            }
        }
    }

    // 2. Forward-splat occupied cells so thin 5 cm walls never disappear when zoomed out.
    for r in 0..scene.rows {
        let wy = scene.min_y_m + (r as f64 + 0.5) * scene.cell_m;
        let row_off = r * scene.cols;
        for c in 0..scene.cols {
            if scene.cells[row_off + c] == OCCUPIED {
                let wx = scene.min_x_m + (c as f64 + 0.5) * scene.cell_m;
                let (px, py) = to_px(Point::new(wx, wy));
                if (0..CANVAS_W as i32).contains(&px) && (0..CANVAS_H as i32).contains(&py) {
                    canvas.set(px, py, COL_WALL);
                }
            }
        }
    }

    // 3. Subtle 1 m range ring around Mouse for immediate scale perception.
    let r_1m = px_per_m.round() as i32;
    if (8..=48).contains(&r_1m) {
        let (mx, my) = to_px(origin.position);
        canvas.circle(mx, my, r_1m, COL_GRID);
    }

    // 4. Historical trail (soft green thin line).
    if scene.trail.len() >= 2 {
        for win in scene.trail.windows(2) {
            let (x0, y0) = to_px(win[0]);
            let (x1, y1) = to_px(win[1]);
            canvas.line(x0, y0, x1, y1, COL_TEAL, false);
        }
    }

    // 5. Landmarks (purple dots; keep-out ringed in red).
    for lm in &scene.landmarks {
        let (lx, ly) = to_px(lm.position);
        let r_px = (lm.radius_m * px_per_m).round().clamp(2.0, 12.0) as i32;
        if lm.keep_out {
            canvas.circle(lx, ly, r_px, COL_RED);
        }
        canvas.disk(lx, ly, r_px.min(3), COL_LANDMARK);
    }

    // 6. Tracked front-ToF low obstacles (amber disks).
    for obs in &scene.tracked_low_obstacles {
        let (ox, oy) = to_px(obs.position);
        canvas.disk(ox, oy, 2, COL_AMBER);
    }

    // 7. Tactile console-bump obstacles (red diamonds).
    for bump in &scene.tactile_obstacles {
        let (bx, by) = to_px(bump.position);
        canvas.diamond(bx, by, 2, COL_RED, true);
    }
}

/// Render a full-color 104×104 forward-up Navigation Map for the 1.69" console.
///
/// Uses `rover_pose` as the authoritative forward-up display reference when known so
/// world-frame walls and routes always align with Mouse's live nose; when `rover_pose`
/// is unavailable, renders an explicitly labeled route-only schematic without guessing
/// room orientation.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_nav_map_console(
    scene: Option<&SpatialMap>,
    rover_pose: Option<MapPose>,
    route_world: &[(f64, f64)],
    active_segment: usize,
    segment_fraction: f64,
    show_progress_marker: bool,
    title: &str,
    subtitle: &str,
) -> ConsoleCanvasFrame {
    let mut canvas = IndexedCanvas::new(MAP_PALETTE_RGB565);

    let schematic_mode = rover_pose.is_none();
    let origin = if let Some(pose) = rover_pose {
        pose
    } else if route_world.len() >= 2 {
        let (x0, y0) = route_world[0];
        let (x1, y1) = *route_world.last().unwrap();
        let hdg = (x1 - x0).atan2(y1 - y0).to_degrees();
        MapPose {
            position: Point::new(x0, y0),
            heading_deg: if hdg.is_finite() { hdg } else { 0.0 },
        }
    } else {
        MapPose::default()
    };

    // Fit bounding box in forward-up meters around Mouse + route + local explored context.
    let mut min_rx = -1.1_f64;
    let mut max_rx = 1.1_f64;
    let mut min_fy = -0.9_f64;
    let mut max_fy = 1.4_f64;
    for &(wx, wy) in route_world {
        let (rx, fy) = world_to_forward_up(origin, Point::new(wx, wy));
        min_rx = min_rx.min(rx - 0.35);
        max_rx = max_rx.max(rx + 0.35);
        min_fy = min_fy.min(fy - 0.35);
        max_fy = max_fy.max(fy + 0.35);
    }
    if !schematic_mode && let Some(s) = scene {
        for lm in &s.landmarks {
            let (rx, fy) = world_to_forward_up(origin, lm.position);
            if rx.hypot(fy) <= 3.0 {
                min_rx = min_rx.min(rx - 0.25);
                max_rx = max_rx.max(rx + 0.25);
                min_fy = min_fy.min(fy - 0.25);
                max_fy = max_fy.max(fy + 0.25);
            }
        }
    }

    let span_x = (max_rx - min_rx).max(0.8);
    let span_y = (max_fy - min_fy).max(0.8);
    let px_per_m = ((CANVAS_W as f64 - 8.0) / span_x).min((CANVAS_H as f64 - 8.0) / span_y);
    let mid_rx = 0.5 * (min_rx + max_rx);
    let mid_fy = 0.5 * (min_fy + max_fy);
    let cx = (CANVAS_W as f64 * 0.5) - mid_rx * px_per_m;
    let cy = (CANVAS_H as f64 * 0.5) + mid_fy * px_per_m;

    let to_px = |p: Point| -> (i32, i32) {
        let (rx, fy) = world_to_forward_up(origin, p);
        (
            (cx + rx * px_per_m).round() as i32,
            (cy - fy * px_per_m).round() as i32,
        )
    };

    if !schematic_mode && let Some(s) = scene {
        draw_scene_backdrop(&mut canvas, s, origin, cx, cy, px_per_m);
    } else {
        // Schematic or mapless fallback: subtle coordinate rings centered on origin.
        let (ox, oy) = to_px(origin.position);
        canvas.circle(ox, oy, 24, COL_GRID);
        canvas.circle(ox, oy, 44, COL_GRID);
    }

    // Draw planned + active + completed route polyline on top of map backdrop.
    let mut live_marker_px = to_px(origin.position);
    let mut live_marker_deg: Option<f64> = None;
    if route_world.len() >= 2 {
        let proj: Vec<(i32, i32)> = route_world
            .iter()
            .map(|&(wx, wy)| to_px(Point::new(wx, wy)))
            .collect();
        let total_segs = proj.len() - 1;
        let active_seg = active_segment.min(total_segs.saturating_sub(1));
        let frac = segment_fraction.clamp(0.0, 1.0);

        for seg in 0..total_segs {
            let (x0, y0) = proj[seg];
            let (x1, y1) = proj[seg + 1];
            if show_progress_marker && seg < active_seg {
                canvas.thick_line(x0, y0, x1, y1, COL_DONE, false);
            } else if show_progress_marker && seg == active_seg {
                let mx = (x0 as f64 + (x1 - x0) as f64 * frac).round() as i32;
                let my = (y0 as f64 + (y1 - y0) as f64 * frac).round() as i32;
                if frac > 0.001 {
                    canvas.thick_line(x0, y0, mx, my, COL_LIME, false);
                }
                canvas.thick_line(mx, my, x1, y1, COL_PLAN, true);
                live_marker_px = (mx, my);
                if (active_seg > 0 || frac > 0.001) && ((x1 - x0) != 0 || (y1 - y0) != 0) {
                    // Moving along a segment: orient chevron along active segment tangent.
                    live_marker_deg = Some(((x1 - x0) as f64).atan2((y0 - y1) as f64).to_degrees());
                }
            } else {
                canvas.thick_line(x0, y0, x1, y1, COL_PLAN, true);
            }
        }

        // Start marker (steel disk), intermediate waypoints, and goal marker (red/pink diamond).
        canvas.disk(proj[0].0, proj[0].1, 2, COL_MUTED);
        for (idx, &(wx, wy)) in proj.iter().enumerate().take(total_segs).skip(1) {
            canvas.disk(
                wx,
                wy,
                2,
                if show_progress_marker && idx <= active_seg {
                    COL_DONE
                } else {
                    COL_PLAN
                },
            );
        }
        let goal = *proj.last().unwrap();
        canvas.diamond(goal.0, goal.1, 4, COL_PINK, false);
        canvas.diamond(goal.0, goal.1, 3, COL_RED, true);
        canvas.set(goal.0, goal.1, COL_WHITE);
    }

    // Draw Mouse chevron: straight up (true measured nose) at start/idle/unknown-progress,
    // or oriented along active travel segment once underway.
    if let Some(deg) = live_marker_deg {
        canvas.draw_mouse_arrow_angle(live_marker_px.0, live_marker_px.1, deg);
    } else if !schematic_mode {
        let (mx, my) = to_px(origin.position);
        canvas.draw_mouse_arrow_up(mx, my);
    } else if show_progress_marker && route_world.len() >= 2 {
        canvas.draw_mouse_arrow_up(live_marker_px.0, live_marker_px.1);
    }

    let eff_title = if schematic_mode && !title.to_ascii_uppercase().contains("SCHEM") {
        format!("SCHEM {title}")
    } else {
        title.to_owned()
    };
    let eff_sub = if schematic_mode && subtitle.trim().is_empty() {
        "HDG UNKNOWN".to_owned()
    } else {
        subtitle.to_owned()
    };
    canvas.into_frame(eff_title, eff_sub)
}

/// Render a full-color 104×104 forward-up Survey Compass + Room Map for the 1.69" console.
///
/// 12 o'clock is always Mouse's live nose; recorded survey rays stay world-locked over
/// the live LiDAR room map so you can watch the room rotate cleanly during a sweep.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_survey_console(
    scene: Option<&SpatialMap>,
    planned_world_headings: &[f64],
    recorded_world_headings: &[f64],
    current_world_heading: f64,
    sector_mode: bool,
    status_line: &str,
    clearance_m: Option<f64>,
    low_hazard_cm: Option<u16>,
) -> ConsoleCanvasFrame {
    let mut canvas = IndexedCanvas::new(MAP_PALETTE_RGB565);
    const CX: i32 = 52;
    const CY: i32 = 52;
    const R: f64 = 45.0;

    if let Some(s) = scene {
        let live_origin = MapPose {
            position: s.pose.position,
            heading_deg: current_world_heading,
        };
        // ~2.1 m radius room backdrop centered on Mouse inside the compass ring.
        draw_scene_backdrop(&mut canvas, s, live_origin, CX as f64, CY as f64, 21.0);
    }

    // Concentric compass rings + 12 o'clock nose caret.
    canvas.circle(CX, CY, 21, COL_GRID);
    canvas.circle(CX, CY, R as i32, COL_RIM);
    canvas.circle(CX, CY, R as i32 - 1, COL_GRID);
    for dx in -2_i32..=2 {
        let dy = dx.abs();
        canvas.set(CX + dx, 4 + dy, COL_MOUSE);
    }
    canvas.set(CX, 3, COL_WHITE);

    let ray_pt = |rel_deg: f64, radius: f64| -> (i32, i32) {
        let rad = rel_deg.to_radians();
        (
            (CX as f64 + rad.sin() * radius).round() as i32,
            (CY as f64 - rad.cos() * radius).round() as i32,
        )
    };

    // Planned stops: amber dashed spokes + crisp rim ticks.
    for &planned in planned_world_headings {
        let rel = shortest_deg(current_world_heading, planned);
        let (x0, y0) = ray_pt(rel, 12.0);
        let (x1, y1) = ray_pt(rel, R - 2.0);
        canvas.line(x0, y0, x1, y1, COL_AMBER, true);
        let (tx0, ty0) = ray_pt(rel, R - 6.0);
        canvas.thick_line(tx0, ty0, x1, y1, COL_AMBER, false);
    }

    // Recorded stops: solid green world-locked spokes + glowing lime rim dots.
    for &rec in recorded_world_headings {
        let rel = shortest_deg(current_world_heading, rec);
        let (tx, ty) = ray_pt(rel, R - 4.0);
        canvas.thick_line(CX, CY, tx, ty, COL_DONE, false);
        canvas.disk(tx, ty, 3, COL_LIME);
        canvas.set(tx, ty, COL_WHITE);
    }

    // Live forward-up Mouse chevron at center.
    canvas.draw_mouse_arrow_up(CX, CY);

    let title = format!(
        "{} {}/{}",
        if sector_mode { "SECTOR" } else { "SURVEY" },
        recorded_world_headings.len(),
        planned_world_headings.len().max(1)
    );
    let tail = if let Some(cm) = low_hazard_cm {
        format!("! LOW {cm}CM")
    } else if let Some(clr) = clearance_m.filter(|v| v.is_finite() && *v > 0.0) {
        format!("CLR {clr:.2}M")
    } else if recorded_world_headings.is_empty() {
        String::new()
    } else {
        "CLR N/A".to_owned()
    };
    let st_trim = status_line.trim();
    let subtitle = match (st_trim.is_empty(), tail.is_empty()) {
        (true, true) => "SURVEY".to_owned(),
        (true, false) => tail,
        (false, true) => st_trim.to_owned(),
        (false, false) => format!("{st_trim}  {tail}"),
    };
    canvas.into_frame(title, subtitle)
}

#[derive(Clone, Copy)]
struct WeightedRgb {
    r: u8,
    g: u8,
    b: u8,
    weight: u32,
}

fn median_cut_palette(
    pixels_rgb: &[[u8; 3]],
    reserve_bg: Option<[u8; 3]>,
) -> [[u8; 3]; CANVAS_PALETTE_COLORS] {
    let mut counts: HashMap<[u8; 3], u32> = HashMap::new();
    for &rgb in pixels_rgb {
        // Quantize lightly to 5-6-5 space so unique colors merge cleanly before median-cut.
        let q = rgb565_to_rgb888(rgb565(rgb[0], rgb[1], rgb[2]));
        *counts.entry(q).or_insert(0) += 1;
    }
    let mut items: Vec<WeightedRgb> = counts
        .into_iter()
        .map(|([r, g, b], weight)| WeightedRgb { r, g, b, weight })
        .collect();
    // Deterministic ordering independent of HashMap randomization.
    items.sort_by_key(|c| (c.r, c.g, c.b));

    let max_buckets = if reserve_bg.is_some() {
        CANVAS_PALETTE_COLORS - 1
    } else {
        CANVAS_PALETTE_COLORS
    };

    let mut boxes: Vec<Vec<WeightedRgb>> = if items.is_empty() {
        Vec::new()
    } else {
        vec![items]
    };

    while boxes.len() < max_buckets {
        // Pick the splittable box with largest weighted color span.
        let mut best_idx = None;
        let mut best_score = 0u64;
        let mut best_axis = 0u8;
        for (idx, b) in boxes.iter().enumerate() {
            if b.len() < 2 {
                continue;
            }
            let (mut rmin, mut rmax) = (255u8, 0u8);
            let (mut gmin, mut gmax) = (255u8, 0u8);
            let (mut bmin, mut bmax) = (255u8, 0u8);
            let mut total_w = 0u64;
            for p in b {
                rmin = rmin.min(p.r);
                rmax = rmax.max(p.r);
                gmin = gmin.min(p.g);
                gmax = gmax.max(p.g);
                bmin = bmin.min(p.b);
                bmax = bmax.max(p.b);
                total_w += u64::from(p.weight);
            }
            let rr = u64::from(rmax - rmin) * 2;
            let gr = u64::from(gmax - gmin) * 4;
            let br = u64::from(bmax - bmin) * 3;
            let (axis, range) = if gr >= rr && gr >= br {
                (1u8, gr)
            } else if br >= rr {
                (2u8, br)
            } else {
                (0u8, rr)
            };
            if range == 0 {
                continue;
            }
            let score = range * total_w.max(1);
            if score > best_score {
                best_score = score;
                best_idx = Some(idx);
                best_axis = axis;
            }
        }
        let Some(idx) = best_idx else {
            break;
        };
        let mut target = boxes.swap_remove(idx);
        match best_axis {
            0 => target.sort_by_key(|p| (p.r, p.g, p.b)),
            1 => target.sort_by_key(|p| (p.g, p.r, p.b)),
            _ => target.sort_by_key(|p| (p.b, p.g, p.r)),
        }
        let half_w: u64 = target.iter().map(|p| u64::from(p.weight)).sum::<u64>() / 2;
        let mut acc = 0u64;
        let mut split = 1usize;
        for (i, p) in target.iter().enumerate() {
            acc += u64::from(p.weight);
            if acc >= half_w {
                split = (i + 1).clamp(1, target.len() - 1);
                break;
            }
        }
        let right = target.split_off(split);
        boxes.push(target);
        boxes.push(right);
    }

    let mut out = [[10u8, 14, 24]; CANVAS_PALETTE_COLORS];
    let mut slot = 0usize;
    if let Some(bg) = reserve_bg {
        out[0] = bg;
        slot = 1;
    }
    for b in boxes {
        if slot >= CANVAS_PALETTE_COLORS {
            break;
        }
        let mut rs = 0u64;
        let mut gs = 0u64;
        let mut bs = 0u64;
        let mut ws = 0u64;
        for p in b {
            let w = u64::from(p.weight);
            rs += u64::from(p.r) * w;
            gs += u64::from(p.g) * w;
            bs += u64::from(p.b) * w;
            ws += w;
        }
        if ws > 0 {
            out[slot] = [
                ((rs + ws / 2) / ws) as u8,
                ((gs + ws / 2) / ws) as u8,
                ((bs + ws / 2) / ws) as u8,
            ];
            slot += 1;
        }
    }
    out
}

fn nearest_palette_index(rgb: [u8; 3], palette: &[[u8; 3]; CANVAS_PALETTE_COLORS]) -> u8 {
    let mut best = 0u8;
    let mut best_dist = i64::MAX;
    for (idx, p) in palette.iter().enumerate() {
        let dr = i64::from(rgb[0]) - i64::from(p[0]);
        let dg = i64::from(rgb[1]) - i64::from(p[1]);
        let db = i64::from(rgb[2]) - i64::from(p[2]);
        let dist = 2 * dr * dr + 4 * dg * dg + 3 * db * db;
        if dist < best_dist {
            best_dist = dist;
            best = idx as u8;
        }
    }
    best
}

/// Decode a PNG/JPEG/GIF sketch from `/scratch`, letterbox onto `104×104`, quantize to a
/// custom 16-color RGB565 palette, and return the frame + source dimensions.
pub(super) fn encode_sketch_to_console_canvas(
    raw: &[u8],
    rel_name: &str,
    title: Option<&str>,
    subtitle: Option<&str>,
) -> Result<(ConsoleCanvasFrame, u32, u32), String> {
    let img = image::load_from_memory(raw)
        .map_err(|e| format!("failed to decode sketch {rel_name}: {e}"))?;
    let src_w = img.width().max(1);
    let src_h = img.height().max(1);
    let rgba = img.to_rgba8();

    let bg_rgb = [10u8, 14, 24];
    // Composite alpha over deep console navy BEFORE resizing so hidden RGB channels under
    // transparent pixels can never bleed into filtered edge colors.
    let mut composited = image::RgbImage::new(src_w, src_h);
    for (x, y, p) in rgba.enumerate_pixels() {
        let a = u16::from(p.0[3]);
        let inv = 255u16 - a;
        let rgb = [
            ((u16::from(p.0[0]) * a + u16::from(bg_rgb[0]) * inv + 127) / 255) as u8,
            ((u16::from(p.0[1]) * a + u16::from(bg_rgb[1]) * inv + 127) / 255) as u8,
            ((u16::from(p.0[2]) * a + u16::from(bg_rgb[2]) * inv + 127) / 255) as u8,
        ];
        composited.put_pixel(x, y, image::Rgb(rgb));
    }

    // Aspect-preserving letterbox inside 104×104. Use Nearest for tiny pixel art so crisp edges
    // never blur; use Triangle for larger sketches/diagrams/photos.
    let scale = (CANVAS_W as f64 / src_w as f64).min(CANVAS_H as f64 / src_h as f64);
    let dst_w = ((src_w as f64 * scale).round() as u32).clamp(1, CANVAS_W as u32);
    let dst_h = ((src_h as f64 * scale).round() as u32).clamp(1, CANVAS_H as u32);
    let filter = if src_w <= CANVAS_W as u32 && src_h <= CANVAS_H as u32 {
        FilterType::Nearest
    } else {
        FilterType::Triangle
    };
    let resized = image::imageops::resize(&composited, dst_w, dst_h, filter);

    let ox = (CANVAS_W as u32 - dst_w) / 2;
    let oy = (CANVAS_H as u32 - dst_h) / 2;
    let letterboxed = dst_w < CANVAS_W as u32 || dst_h < CANVAS_H as u32;

    let mut rgb_grid = vec![bg_rgb; CANVAS_W * CANVAS_H];
    let mut content_pixels = Vec::with_capacity((dst_w * dst_h) as usize);
    for y in 0..dst_h {
        for x in 0..dst_w {
            let rgb = resized.get_pixel(x, y).0;
            let gx = (ox + x) as usize;
            let gy = (oy + y) as usize;
            rgb_grid[gy * CANVAS_W + gx] = rgb;
            content_pixels.push(rgb);
        }
    }

    let pal_rgb = median_cut_palette(&content_pixels, letterboxed.then_some(bg_rgb));
    let pal_565: [u16; CANVAS_PALETTE_COLORS] =
        std::array::from_fn(|i| rgb565(pal_rgb[i][0], pal_rgb[i][1], pal_rgb[i][2]));

    let mut canvas = IndexedCanvas::new(pal_565);
    for y in 0..CANVAS_H {
        for x in 0..CANVAS_W {
            let idx = if letterboxed
                && ((x as u32) < ox
                    || (x as u32) >= ox + dst_w
                    || (y as u32) < oy
                    || (y as u32) >= oy + dst_h)
            {
                0
            } else {
                nearest_palette_index(rgb_grid[y * CANVAS_W + x], &pal_rgb)
            };
            canvas.set(x as i32, y as i32, idx);
        }
    }

    let default_title = std::path::Path::new(rel_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| sanitize_console_ascii(s, CANVAS_TITLE_MAX_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "SKETCH".to_owned());
    let effective_title = title
        .map(|s| sanitize_console_ascii(s, CANVAS_TITLE_MAX_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or(default_title);
    let effective_sub = subtitle
        .map(|s| sanitize_console_ascii(s, CANVAS_SUBTITLE_MAX_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "SKETCH".to_owned());
    Ok((
        canvas.into_frame(effective_title, effective_sub),
        src_w,
        src_h,
    ))
}

fn shortest_deg(from: f64, to: f64) -> f64 {
    (to - from + 180.0).rem_euclid(360.0) - 180.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mouse::landmarks::{Landmark, TactileObstacle, TrackedLowObstacle};

    fn sample_scene() -> SpatialMap {
        let cols = 40;
        let rows = 40;
        let mut cells = vec![FREE; cols * rows];
        for c in 0..cols {
            cells[c] = OCCUPIED;
            cells[(rows - 1) * cols + c] = OCCUPIED;
        }
        for r in 0..rows {
            cells[r * cols] = OCCUPIED;
            cells[r * cols + cols - 1] = OCCUPIED;
        }
        SpatialMap {
            revision: 4,
            pose: MapPose {
                position: Point::new(0.0, 0.0),
                heading_deg: 0.0,
            },
            min_x_m: -1.0,
            min_y_m: -1.0,
            cell_m: 0.05,
            cols,
            rows,
            cells,
            pan_deg: None,
            camera_fov_deg: Some(102.0),
            camera_fov_calibrated: false,
            trail: vec![Point::new(0.0, -0.4), Point::new(0.0, 0.0)],
            trail_headings_deg: vec![],
            trail_saved_to_disk: false,
            sightings: vec![],
            viewpoints: vec![],
            landmarks: vec![Landmark {
                label: "box".into(),
                position: Point::new(0.4, 0.5),
                radius_m: 0.15,
                keep_out: true,
                visual_only: false,
            }],
            tracked_low_obstacles: vec![TrackedLowObstacle {
                id: 1,
                position: Point::new(-0.3, 0.4),
                z_m: 0.04,
                radius_m: 0.08,
                state: "confirmed".into(),
                hits: 3,
            }],
            invalid_tracked_low_obstacles: 0,
            tactile_obstacles: vec![TactileObstacle {
                id: 1,
                position: Point::new(0.0, 0.3),
                radius_m: 0.08,
                dir: "front".into(),
                peak_mg: 820,
                hits: 1,
            }],
            pose_uncertain: false,
            pose_uncertain_reason: None,
        }
    }

    #[test]
    fn nav_map_console_renders_walls_route_landmarks_and_valid_rle_payload() {
        let scene = sample_scene();
        let frame = render_nav_map_console(
            Some(&scene),
            Some(scene.pose),
            &[(0.0, 0.0), (0.0, 0.5), (0.4, 0.8)],
            1,
            0.5,
            true,
            "GOTO SEG 2/2",
            "0.25M REMAINING",
        );
        assert_eq!(frame.title, "GOTO SEG 2/2");
        assert_eq!(frame.subtitle, "0.25M REMAINING");
        let payload = frame.to_console_payload(true, 15.0, "activity");
        assert_eq!(
            payload["canvas"]["palette_rgb565"]
                .as_array()
                .unwrap()
                .len(),
            16
        );
        assert!(payload["canvas"]["pixels_rle_b64"].as_str().unwrap().len() > 20);

        // Multiple distinct map colors (floor, wall, planned route, Mouse gold, goal red) appear.
        let mut seen = [false; 16];
        for b in frame.packed_pixels {
            seen[((b >> 4) & 0x0F) as usize] = true;
            seen[(b & 0x0F) as usize] = true;
        }
        assert!(seen[COL_FLOOR as usize]);
        assert!(seen[COL_WALL as usize]);
        assert!(seen[COL_MOUSE as usize]);
        assert!(seen[COL_RED as usize]);

        let png = frame.render_preview_png().unwrap();
        let dec = image::load_from_memory(&png).unwrap();
        assert_eq!((dec.width(), dec.height()), (208, 208));
    }

    #[test]
    fn survey_console_rotates_recorded_spokes_and_includes_room_backdrop() {
        let scene = sample_scene();
        let frame = render_survey_console(
            Some(&scene),
            &[0.0, 90.0, 180.0, 270.0],
            &[0.0],
            90.0,
            false,
            "HDG +90",
            Some(0.85),
            None,
        );
        assert_eq!(frame.title, "SURVEY 1/4");
        assert!(frame.subtitle.contains("CLR 0.85M"));
        let mut seen = [false; 16];
        for b in frame.packed_pixels {
            seen[((b >> 4) & 0x0F) as usize] = true;
            seen[(b & 0x0F) as usize] = true;
        }
        assert!(seen[COL_WALL as usize]);
        assert!(seen[COL_DONE as usize]);
        assert!(seen[COL_AMBER as usize]);
        assert!(seen[COL_MOUSE as usize]);
    }

    #[test]
    fn sketch_quantizer_preserves_distinct_colors_and_letterboxes_cleanly() {
        // Synthesize a 40x20 4-color sketch (red, green, blue, yellow quadrants).
        let mut rgb = vec![0u8; 40 * 20 * 3];
        for y in 0..20 {
            for x in 0..40 {
                let col = match (x < 20, y < 10) {
                    (true, true) => [240u8, 30, 30],
                    (false, true) => [30, 220, 60],
                    (true, false) => [40, 110, 250],
                    (false, false) => [250, 220, 40],
                };
                let o = (y * 40 + x) * 3;
                rgb[o..o + 3].copy_from_slice(&col);
            }
        }
        let mut png = Vec::new();
        PngEncoder::new(Cursor::new(&mut png))
            .write_image(&rgb, 40, 20, ColorType::Rgb8.into())
            .unwrap();

        let (frame, sw, sh) =
            encode_sketch_to_console_canvas(&png, "quad_art.png", Some("ROOM SKETCH"), None)
                .unwrap();
        assert_eq!((sw, sh), (40, 20));
        assert_eq!(frame.title, "ROOM SKETCH");
        // Top & bottom letterbox bars use palette index 0 (deep console navy).
        assert_eq!(frame.packed_pixels[0], 0);
        // Quantized palette contains distinct vibrant RGB565 colors (> 4 non-bg colors).
        let unique_colors: std::collections::HashSet<u16> =
            frame.palette_rgb565.iter().copied().collect();
        assert!(
            unique_colors.len() >= 5,
            "palette={:?}",
            frame.palette_rgb565
        );
    }

    #[test]
    fn nav_map_console_rotates_with_measured_rover_heading_and_marks_unknown_heading_schematic() {
        // B3: Same eastbound route (+X) with rover heading 0 deg (North) vs 90 deg (East).
        let route = [(0.0, 0.0), (0.8, 0.0)];
        let f_north = render_nav_map_console(
            None,
            Some(MapPose {
                position: Point::new(0.0, 0.0),
                heading_deg: 0.0,
            }),
            &route,
            0,
            0.0,
            true,
            "GOTO SEG 1/1",
            "0.80M REMAINING",
        );
        let f_east = render_nav_map_console(
            None,
            Some(MapPose {
                position: Point::new(0.0, 0.0),
                heading_deg: 90.0,
            }),
            &route,
            0,
            0.0,
            true,
            "GOTO SEG 1/1",
            "0.80M REMAINING",
        );
        assert_ne!(
            f_north.packed_pixels, f_east.packed_pixels,
            "eastbound route must render differently when facing 0 deg vs 90 deg"
        );
        // Find goal red pixels: facing North -> east goal is to the RIGHT (avg x > 62);
        // facing East -> east goal is UP ahead (avg y < 40).
        let avg_red = |f: &ConsoleCanvasFrame| -> (f64, f64) {
            let (mut sx, mut sy, mut n) = (0.0, 0.0, 0.0);
            for y in 0..CANVAS_H {
                for x in 0..CANVAS_W {
                    let b = f.packed_pixels[y * (CANVAS_W / 2) + (x / 2)];
                    let idx = if x % 2 == 0 { b >> 4 } else { b & 0x0F };
                    if idx == COL_RED {
                        sx += x as f64;
                        sy += y as f64;
                        n += 1.0;
                    }
                }
            }
            assert!(n > 0.0);
            (sx / n, sy / n)
        };
        let (nx, ny) = avg_red(&f_north);
        let (ex, ey) = avg_red(&f_east);
        assert!(
            nx > 62.0 && (ny - 52.0).abs() < 15.0,
            "north goal at ({nx:.1},{ny:.1})"
        );
        assert!(
            (ex - 52.0).abs() < 12.0 && ey < 42.0,
            "east goal at ({ex:.1},{ey:.1})"
        );

        // Unknown pose explicitly labels schematic instead of pretending forward-up room orientation.
        let f_unk = render_nav_map_console(None, None, &route, 0, 0.0, true, "GOTO", "");
        assert!(f_unk.title.contains("SCHEM"));
        assert_eq!(f_unk.subtitle, "HDG UNKNOWN");
    }

    #[test]
    fn sketch_quantizer_is_invariant_to_hidden_rgb_under_transparent_pixels() {
        // N3: 208x208 RGBA images with identical visible white square and alpha=0 border
        // carrying different hidden RGB values must quantize identically.
        let make_png = |hidden_rgb: [u8; 3]| -> Vec<u8> {
            let mut rgba = vec![0u8; 208 * 208 * 4];
            for y in 0..208 {
                for x in 0..208 {
                    let o = (y * 208 + x) * 4;
                    if (64..144).contains(&x) && (64..144).contains(&y) {
                        rgba[o..o + 4].copy_from_slice(&[230, 230, 230, 255]);
                    } else {
                        rgba[o..o + 4].copy_from_slice(&[
                            hidden_rgb[0],
                            hidden_rgb[1],
                            hidden_rgb[2],
                            0,
                        ]);
                    }
                }
            }
            let mut out = Vec::new();
            PngEncoder::new(Cursor::new(&mut out))
                .write_image(&rgba, 208, 208, ColorType::Rgba8.into())
                .unwrap();
            out
        };
        let (f_black, _, _) =
            encode_sketch_to_console_canvas(&make_png([0, 0, 0]), "a.png", None, None).unwrap();
        let (f_red, _, _) =
            encode_sketch_to_console_canvas(&make_png([255, 0, 0]), "b.png", None, None).unwrap();
        let (f_blue, _, _) =
            encode_sketch_to_console_canvas(&make_png([0, 0, 255]), "c.png", None, None).unwrap();
        assert_eq!(f_black.palette_rgb565, f_red.palette_rgb565);
        assert_eq!(f_black.palette_rgb565, f_blue.palette_rgb565);
        assert_eq!(f_black.packed_pixels, f_red.packed_pixels);
        assert_eq!(f_black.packed_pixels, f_blue.packed_pixels);
    }

    #[test]
    fn survey_console_never_invents_sensor_ok_when_clearance_missing() {
        // B5: Starting frame and missing-clearance frame must not fabricate "LIDAR/TOF OK".
        let start =
            render_survey_console(None, &[0.0, 90.0], &[], 0.0, false, "STARTING", None, None);
        assert_eq!(start.subtitle, "STARTING");
        let mid =
            render_survey_console(None, &[0.0, 90.0], &[0.0], 0.0, false, "HDG +0", None, None);
        assert!(mid.subtitle.contains("CLR N/A"), "sub={}", mid.subtitle);
        assert!(!mid.subtitle.contains("OK"), "sub={}", mid.subtitle);
    }
}
