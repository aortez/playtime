//! CPU-only rasterizer. Also used by Playtime's standalone Mouse adapter.
use super::landmarks::{FREE, OCCUPIED, Point, SpatialMap};
use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use tiny_skia::{FillRule, Mask, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

pub const WIDTH: u32 = 1024;
pub const HEIGHT: u32 = 800;
type Color = [u8; 4];
type XY = (f32, f32);
const INK: Color = [19, 33, 49, 255];
const DIM: Color = [81, 102, 121, 255];
const PAPER: Color = [249, 250, 246, 255];
const FLOOR: Color = [255, 255, 255, 255];
const HAZE: Color = [213, 223, 231, 255];
const TEAL: Color = [0, 115, 112, 255];
const BLUE: Color = [25, 84, 192, 255];
const RED: Color = [198, 49, 34, 255];
const AMBER: Color = [233, 157, 21, 255];
const ROUTES: [Color; 5] = [
    BLUE,
    [117, 65, 181, 255],
    [0, 120, 81, 255],
    [135, 76, 21, 255],
    [194, 43, 116, 255],
];

fn paint(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(c[0], c[1], c[2], c[3]);
    p
}

pub(super) struct Canvas {
    pix: Pixmap,
    font: FontRef<'static>,
}
impl Canvas {
    pub(super) fn new(w: u32, h: u32) -> Self {
        Self {
            pix: Pixmap::new(w, h).expect("fixed image size"),
            font: FontRef::try_from_slice(epaint_default_fonts::HACK_REGULAR)
                .expect("embedded font"),
        }
    }
    pub(super) fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: Color) {
        if let Some(r) = Rect::from_xywh(x, y, w, h) {
            self.pix
                .fill_rect(r, &paint(c), Transform::identity(), None);
        }
    }
    pub(super) fn rect_clipped(&mut self, x: f32, y: f32, w: f32, h: f32, c: Color, mask: &Mask) {
        if let Some(r) = Rect::from_xywh(x, y, w, h) {
            self.pix
                .fill_rect(r, &paint(c), Transform::identity(), Some(mask));
        }
    }
    pub(super) fn disk(&mut self, (x, y): XY, r: f32, c: Color) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            self.pix.fill_path(
                &path,
                &paint(c),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    pub(super) fn disk_clipped(&mut self, (x, y): XY, r: f32, c: Color, mask: &Mask) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            self.pix.fill_path(
                &path,
                &paint(c),
                FillRule::Winding,
                Transform::identity(),
                Some(mask),
            );
        }
    }
    pub(super) fn polygon(&mut self, pts: &[XY], c: Color) {
        let mut b = PathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                b.move_to(x, y)
            } else {
                b.line_to(x, y)
            }
        }
        b.close();
        if let Some(path) = b.finish() {
            self.pix.fill_path(
                &path,
                &paint(c),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    pub(super) fn line(&mut self, a: XY, b: XY, width: f32, c: Color) {
        let mut p = PathBuilder::new();
        p.move_to(a.0, a.1);
        p.line_to(b.0, b.1);
        if let Some(path) = p.finish() {
            let stroke = Stroke {
                width,
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            self.pix
                .stroke_path(&path, &paint(c), &stroke, Transform::identity(), None);
        }
    }
    pub(super) fn line_clipped(&mut self, a: XY, b: XY, width: f32, c: Color, mask: &Mask) {
        let mut p = PathBuilder::new();
        p.move_to(a.0, a.1);
        p.line_to(b.0, b.1);
        if let Some(path) = p.finish() {
            let stroke = Stroke {
                width,
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            self.pix
                .stroke_path(&path, &paint(c), &stroke, Transform::identity(), Some(mask));
        }
    }
    pub(super) fn text_width(&self, size: f32, label: &str) -> f32 {
        let font = self.font.as_scaled(PxScale::from(size));
        label
            .chars()
            .map(|ch| font.h_advance(font.glyph_id(ch)))
            .sum()
    }
    pub(super) fn text(&mut self, mut x: f32, y: f32, size: f32, label: &str, c: Color) {
        let scale = PxScale::from(size);
        let font = self.font.as_scaled(scale);
        let w = self.pix.width() as i32;
        let h = self.pix.height() as i32;
        for ch in label.chars() {
            let id = font.glyph_id(ch);
            if let Some(g) = self
                .font
                .outline_glyph(id.with_scale_and_position(scale, point(x, y)))
            {
                let bounds = g.px_bounds();
                let buf = self.pix.data_mut();
                g.draw(|xx, yy, alpha| {
                    let px = bounds.min.x as i32 + xx as i32;
                    let py = bounds.min.y as i32 + yy as i32;
                    if (0..w).contains(&px) && (0..h).contains(&py) {
                        let i = ((py * w + px) * 4) as usize;
                        for k in 0..3 {
                            buf[i + k] =
                                ((1. - alpha) * buf[i + k] as f32 + alpha * c[k] as f32) as u8;
                        }
                    }
                });
            }
            x += font.h_advance(id);
        }
    }
    pub(super) fn circle_stroke(&mut self, (x, y): XY, r: f32, width: f32, c: Color) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            let stroke = Stroke {
                width,
                ..Default::default()
            };
            self.pix
                .stroke_path(&path, &paint(c), &stroke, Transform::identity(), None);
        }
    }
    pub(super) fn circle_stroke_clipped(
        &mut self,
        (x, y): XY,
        r: f32,
        width: f32,
        c: Color,
        mask: &Mask,
    ) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            let stroke = Stroke {
                width,
                ..Default::default()
            };
            self.pix
                .stroke_path(&path, &paint(c), &stroke, Transform::identity(), Some(mask));
        }
    }
    pub(super) fn blit_rgb(&mut self, dx: u32, dy: u32, sw: u32, sh: u32, rgb: &[u8]) {
        let cw = self.pix.width();
        let ch = self.pix.height();
        let dst = self.pix.data_mut();
        for sy in 0..sh {
            let ty = dy + sy;
            if ty >= ch {
                break;
            }
            for sx in 0..sw {
                let tx = dx + sx;
                if tx >= cw {
                    break;
                }
                let si = ((sy * sw + sx) * 3) as usize;
                let di = ((ty * cw + tx) * 4) as usize;
                if si + 2 < rgb.len() && di + 3 < dst.len() {
                    dst[di] = rgb[si];
                    dst[di + 1] = rgb[si + 1];
                    dst[di + 2] = rgb[si + 2];
                    dst[di + 3] = 255;
                }
            }
        }
    }
    pub(super) fn finish(self) -> Result<Vec<u8>, String> {
        self.pix.encode_png().map_err(|e| e.to_string())
    }
    pub(super) fn finish_jpeg(self, quality: u8) -> Result<Vec<u8>, String> {
        let w = self.pix.width();
        let h = self.pix.height();
        let rgba = self.pix.data();
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in rgba.chunks_exact(4) {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
        enc.encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }
}

fn offset(p: XY, angle: f32, length: f32) -> XY {
    let (s, c) = angle.to_radians().sin_cos();
    (p.0 + s * length, p.1 - c * length)
}

const CENTER: XY = (382., 420.);
fn project(map: &SpatialMap, pt: Point, ppm: f32) -> XY {
    let (f, r) = map.pose.local(pt);
    (CENTER.0 + r as f32 * ppm, CENTER.1 - f as f32 * ppm)
}

/// Produce a robot-centred map, looking up the page in the direction of the chassis.
pub fn render_png(map: &SpatialMap) -> Result<Vec<u8>, String> {
    map.validate()?;
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    let c = &mut canvas;
    c.rect(0., 0., WIDTH as f32, HEIGHT as f32, PAPER);
    // Fit known cells (a large unexplored border must not shrink a small room).
    let mut extent = 1.3_f64;
    for (i, &state) in map.cells.iter().enumerate() {
        if state == 0 {
            continue;
        }
        let p = Point::new(
            map.min_x_m + (0.5 + (i % map.cols) as f64) * map.cell_m,
            map.min_y_m + (0.5 + (i / map.cols) as f64) * map.cell_m,
        );
        let (f, r) = map.pose.local(p);
        extent = extent.max(f.abs()).max(r.abs());
    }
    for pt in map
        .landmarks
        .iter()
        .map(|p| p.position)
        .chain(map.viewpoints.iter().map(|v| v.pose.position))
        .chain(map.trail.iter().copied())
    {
        let (f, r) = map.pose.local(pt);
        extent = extent.max(f.abs()).max(r.abs());
    }
    for track in &map.tracked_low_obstacles {
        let (f, r) = map.pose.local(track.position);
        let pad = track.radius_m + 0.08;
        extent = extent.max(f.abs() + pad).max(r.abs() + pad);
    }
    for obs in &map.tactile_obstacles {
        let (f, r) = map.pose.local(obs.position);
        let pad = obs.radius_m + 0.08;
        extent = extent.max(f.abs() + pad).max(r.abs() + pad);
    }
    let ppm = (326. / (extent + map.cell_m)) as f32;
    let xy = |p| project(map, p, ppm);
    let mut map_mask = Mask::new(WIDTH, HEIGHT).expect("fixed mask size");
    if let Some(panel) = Rect::from_xywh(22., 60., 720., 720.)
        && let Some(path) = PathBuilder::from_rect(panel).into()
    {
        map_mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
    }
    let (sin, cos) = map.pose.heading_deg.to_radians().sin_cos();
    let pixels = c.pix.data_mut();
    for y in 60..780 {
        let f = (CENTER.1 - y as f32) / ppm;
        for x in 22..742 {
            let r = (x as f32 - CENTER.0) / ppm;
            let pos = Point::new(
                map.pose.position.x_m + f as f64 * sin + r as f64 * cos,
                map.pose.position.y_m + f as f64 * cos - r as f64 * sin,
            );
            let grid = ((f * 2.).round() - f * 2.)
                .abs()
                .min(((r * 2.).round() - r * 2.).abs())
                * ppm
                < 0.9;
            let color = match map.cell(pos) {
                Some(OCCUPIED) => INK,
                Some(FREE) => {
                    if grid {
                        [227, 235, 236, 255]
                    } else {
                        FLOOR
                    }
                }
                _ => {
                    if grid {
                        [196, 209, 220, 255]
                    } else {
                        HAZE
                    }
                }
            };
            let i = (y * WIDTH as usize + x) * 4;
            pixels[i..i + 4].copy_from_slice(&color);
        }
    }
    // Draw the optical fan only when the geometry is reported.
    if let Some((pan, fov)) = map.pan_deg.zip(map.camera_fov_deg) {
        let half = fov as f32 / 2.;
        let pan = pan as f32;
        let length = (ppm * 1.45).min(295.);
        let mut fan = vec![CENTER];
        for i in 0..=48 {
            fan.push(offset(
                CENTER,
                pan - half + 2. * half * (i as f32) / 48.,
                length,
            ));
        }
        let fill_alpha = if map.camera_fov_calibrated { 66 } else { 42 };
        c.polygon(&fan, [248, 186, 57, fill_alpha]);
        for a in [pan - half, pan + half] {
            c.line(CENTER, offset(CENTER, a, length), 2., AMBER);
        }
    }
    // Draw subtle observed-heading sightline ticks (true chassis/camera heading only,
    // never fabricating a lens cone when uncalibrated).
    let in_map = |(x, y): XY| (26.0..=738.0).contains(&x) && (64.0..=776.0).contains(&y);
    let tick_len = (ppm * 0.28).clamp(20.0, 44.0);
    for s in &map.sightings {
        let p = xy(s.position);
        let rel = (s.heading_deg - map.pose.heading_deg) as f32;
        let tip = offset(p, rel, tick_len);
        if in_map(p) && in_map(tip) {
            c.line(p, tip, 2.0, [233, 157, 21, 165]);
            c.line(tip, offset(tip, rel + 145.0, 7.0), 1.8, [233, 157, 21, 185]);
            c.line(tip, offset(tip, rel - 145.0, 7.0), 1.8, [233, 157, 21, 185]);
            c.disk(p, 2.8, [233, 157, 21, 185]);
        }
    }
    for pair in map.trail.windows(2) {
        c.line(xy(pair[0]), xy(pair[1]), 4., TEAL);
    }
    if let Some(start) = map.trail.first() {
        c.disk(xy(*start), 6., TEAL);
    }
    for (i, v) in map.viewpoints.iter().enumerate() {
        let ink = ROUTES[i % 5];
        let mut from = CENTER;
        for p in &v.path {
            let next = xy(*p);
            c.line(from, next, 6., [255, 255, 255, 194]);
            c.line(from, next, 3., ink);
            from = next;
        }
    }
    // Separate labels for co-located turn-in-place candidates.
    for (i, v) in map.viewpoints.iter().enumerate() {
        let p = xy(v.pose.position);
        let ink = ROUTES[i % 5];
        let rel = (v.pose.heading_deg - map.pose.heading_deg) as f32;
        let target = if (p.0 - CENTER.0).hypot(p.1 - CENTER.1) < 38. {
            let end = offset(CENTER, rel, 64.);
            c.line(CENTER, end, 3., ink);
            end
        } else {
            p
        };
        c.disk(target, 18., FLOOR);
        c.disk(target, 15., ink);
        c.text(
            target.0 - 6.,
            target.1 + 7.,
            22.,
            &v.id.chars().take(1).collect::<String>(),
            FLOOR,
        );
    }
    // Draw ToF obstacle footprints first (clipped to the map panel); non-overlapping
    // labels with leader lines are placed on top after landmarks and the rover body.
    const TOF_RING: [u8; 4] = [217, 119, 6, 255];
    const TOF_FILL: [u8; 4] = [254, 215, 145, 220];
    const TACTILE_RING: [u8; 4] = [204, 38, 126, 255];
    const TACTILE_FILL: [u8; 4] = [252, 198, 226, 220];
    for track in &map.tracked_low_obstacles {
        let p = xy(track.position);
        let r = (track.radius_m as f32 * ppm).max(12.);
        c.disk_clipped(p, r, TOF_FILL, &map_mask);
        c.circle_stroke_clipped(p, r + 1.0, 2.5, TOF_RING, &map_mask);
    }
    for obs in &map.tactile_obstacles {
        let p = xy(obs.position);
        let r = (obs.radius_m as f32 * ppm).max(12.);
        c.disk_clipped(p, r, TACTILE_FILL, &map_mask);
        c.circle_stroke_clipped(p, r + 1.0, 2.5, TACTILE_RING, &map_mask);
        let cross = (r * 0.45).clamp(4., 8.);
        c.line_clipped(
            (p.0 - cross, p.1 - cross),
            (p.0 + cross, p.1 + cross),
            2.0,
            TACTILE_RING,
            &map_mask,
        );
        c.line_clipped(
            (p.0 - cross, p.1 + cross),
            (p.0 + cross, p.1 - cross),
            2.0,
            TACTILE_RING,
            &map_mask,
        );
    }
    let mut occupied_boxes: Vec<(f32, f32, f32, f32)> = Vec::new();
    // Reserve rover body, viewpoint targets, and landmark discs so track badges stay legible.
    occupied_boxes.push((
        CENTER.0 - 26.,
        CENTER.1 - 26.,
        CENTER.0 + 26.,
        CENTER.1 + 26.,
    ));
    for v in &map.viewpoints {
        let p = xy(v.pose.position);
        let rel = (v.pose.heading_deg - map.pose.heading_deg) as f32;
        let target = if (p.0 - CENTER.0).hypot(p.1 - CENTER.1) < 38. {
            offset(CENTER, rel, 64.)
        } else {
            p
        };
        occupied_boxes.push((
            target.0 - 20.,
            target.1 - 20.,
            target.0 + 20.,
            target.1 + 20.,
        ));
    }
    for (i, lm) in map.landmarks.iter().enumerate() {
        let p = xy(lm.position);
        let ink = if lm.keep_out { RED } else { INK };
        let occ_r = if lm.keep_out {
            let r = (lm.radius_m as f32 * ppm).max(12.);
            c.disk_clipped(p, r + 2., RED, &map_mask);
            c.disk_clipped(p, r, [255, 211, 193, 255], &map_mask);
            r.max(15.) + 3.
        } else {
            16.
        };
        occupied_boxes.push((p.0 - occ_r, p.1 - occ_r, p.0 + occ_r, p.1 + occ_r));
        c.disk_clipped(p, 14., FLOOR, &map_mask);
        c.disk_clipped(p, 12., ink, &map_mask);
        c.text(p.0 - 5., p.1 + 5., 17., &(i + 1).to_string(), FLOOR);
    }
    // Body and optical axis.
    c.disk(CENTER, 24., FLOOR);
    c.disk(CENTER, 21., TEAL);
    c.polygon(
        &[(382., 403.), (394., 432.), (382., 427.), (370., 432.)],
        FLOOR,
    );
    if let Some(pan) = map.pan_deg {
        c.disk(offset(CENTER, pan as f32, 22.), 6., AMBER);
    }
    // Place dynamic-width amber `T#` badges on top with leader lines whenever a track sits
    // beneath the rover, a keep-out pin, a viewpoint, or another track badge.
    for track in &map.tracked_low_obstacles {
        let p = xy(track.position);
        let badge = format!("T{}", track.id);
        let bw = (c.text_width(13., &badge) + 10.).max(24.);
        let bh = 18.0_f32;
        let half_w = bw * 0.5;
        let half_h = bh * 0.5;
        let clamp_center = |(cx, cy): XY| -> XY {
            (
                cx.clamp(26. + half_w, 738. - half_w),
                cy.clamp(64. + half_h, 776. - half_h),
            )
        };
        let r = (track.radius_m as f32 * ppm).max(12.);
        let dist = r + half_w + 8.;
        let mut candidates = vec![clamp_center(p)];
        for ring in [dist, dist + 24., dist + 48.] {
            for deg in [45.0_f32, -45., 135., -135., 0., 90., -90., 180.] {
                candidates.push(clamp_center(offset(p, deg, ring)));
            }
        }
        let overlaps = |cx: f32, cy: f32, boxes: &[(f32, f32, f32, f32)]| -> bool {
            let (l, t, rr, b) = (
                cx - half_w - 2.,
                cy - half_h - 2.,
                cx + half_w + 2.,
                cy + half_h + 2.,
            );
            boxes
                .iter()
                .any(|&(ol, ot, orr, ob)| l < orr && rr > ol && t < ob && b > ot)
        };
        let chosen = candidates
            .iter()
            .copied()
            .find(|&(cx, cy)| !overlaps(cx, cy, &occupied_boxes))
            .unwrap_or_else(|| clamp_center(offset(p, 45., dist)));
        if (chosen.0 - p.0).hypot(chosen.1 - p.1) > 4.0 {
            c.line_clipped(p, chosen, 2.0, TOF_RING, &map_mask);
            c.disk_clipped(p, 3.5, TOF_RING, &map_mask);
        }
        let bx = chosen.0 - half_w;
        let by = chosen.1 - half_h;
        c.rect_clipped(bx - 1.5, by - 1.5, bw + 3., bh + 3., FLOOR, &map_mask);
        c.rect_clipped(bx, by, bw, bh, TOF_RING, &map_mask);
        let tw = c.text_width(13., &badge);
        c.text(chosen.0 - tw * 0.5, chosen.1 + 4.5, 13., &badge, FLOOR);
        occupied_boxes.push((bx - 2., by - 2., bx + bw + 2., by + bh + 2.));
    }
    for obs in &map.tactile_obstacles {
        let p = xy(obs.position);
        let badge = format!("B{}", obs.id);
        let bw = (c.text_width(13., &badge) + 10.).max(24.);
        let bh = 18.0_f32;
        let half_w = bw * 0.5;
        let half_h = bh * 0.5;
        let clamp_center = |(cx, cy): XY| -> XY {
            (
                cx.clamp(26. + half_w, 738. - half_w),
                cy.clamp(64. + half_h, 776. - half_h),
            )
        };
        let r = (obs.radius_m as f32 * ppm).max(12.);
        let dist = r + half_w + 8.;
        let mut candidates = vec![clamp_center(p)];
        for ring in [dist, dist + 24., dist + 48.] {
            for deg in [-45.0_f32, 45., -135., 135., 0., 90., -90., 180.] {
                candidates.push(clamp_center(offset(p, deg, ring)));
            }
        }
        let overlaps = |cx: f32, cy: f32, boxes: &[(f32, f32, f32, f32)]| -> bool {
            let (l, t, rr, b) = (
                cx - half_w - 2.,
                cy - half_h - 2.,
                cx + half_w + 2.,
                cy + half_h + 2.,
            );
            boxes
                .iter()
                .any(|&(ol, ot, orr, ob)| l < orr && rr > ol && t < ob && b > ot)
        };
        let chosen = candidates
            .iter()
            .copied()
            .find(|&(cx, cy)| !overlaps(cx, cy, &occupied_boxes))
            .unwrap_or_else(|| clamp_center(offset(p, -45., dist)));
        if (chosen.0 - p.0).hypot(chosen.1 - p.1) > 4.0 {
            c.line_clipped(p, chosen, 2.0, TACTILE_RING, &map_mask);
            c.disk_clipped(p, 3.5, TACTILE_RING, &map_mask);
        }
        let bx = chosen.0 - half_w;
        let by = chosen.1 - half_h;
        c.rect_clipped(bx - 1.5, by - 1.5, bw + 3., bh + 3., FLOOR, &map_mask);
        c.rect_clipped(bx, by, bw, bh, TACTILE_RING, &map_mask);
        let tw = c.text_width(13., &badge);
        c.text(chosen.0 - tw * 0.5, chosen.1 + 4.5, 13., &badge, FLOOR);
        occupied_boxes.push((bx - 2., by - 2., bx + bw + 2., by + bh + 2.));
    }
    c.text(22., 39., 27., "MOUSE   /   LOCAL MAP", INK);
    if map.pose_uncertain {
        c.rect(476., 16., 266., 28., RED);
        c.text(486., 36., 16., "POSE UNCERTAIN (LIFTED)", FLOOR);
    } else {
        c.text(517., 37., 17., "FORWARD IS UP", DIM);
    }
    c.text(758., 38., 18., &format!("REV  {}", map.revision), DIM);
    c.text(766., 83., 20., "FIELD OF VIEW", INK);
    c.text(
        766.,
        112.,
        17.,
        &match map.pan_deg.zip(map.camera_fov_deg) {
            Some((pan, fov)) if map.camera_fov_calibrated => {
                format!("Pan {pan:+.0}°  FOV {fov:.0}°")
            }
            Some((pan, fov)) if pan.abs() >= 0.5 => {
                format!("Pan {pan:+.0}°  ~FOV {fov:.0}°")
            }
            Some((_, fov)) => format!("Approx FOV {fov:.0}°"),
            None if !map.sightings.is_empty() => {
                format!("Uncalibrated · {} views", map.sightings.len())
            }
            None => "Uncalibrated".into(),
        },
        DIM,
    );
    c.text(
        766.,
        137.,
        17.,
        &format!("Yaw {:.0}° CW", map.pose.heading_deg.rem_euclid(360.)),
        DIM,
    );
    for (i, (color, label)) in [
        (FLOOR, "Free"),
        (INK, "Occupied"),
        (HAZE, "Unknown"),
        (AMBER, "Camera"),
        (TEAL, "Trail"),
        (RED, "Keep out"),
    ]
    .iter()
    .enumerate()
    {
        let x = 766. + (i % 2) as f32 * 121.;
        let y = 170. + (i / 2) as f32 * 29.;
        c.rect(x, y - 13., 15., 15., DIM);
        c.rect(x + 1., y - 12., 13., 13., *color);
        c.text(x + 22., y, 18., label, INK);
    }
    c.line((766., 253.), (1000., 253.), 1., HAZE);
    c.text(766., 286., 20., "VIEWPOINTS", INK);
    c.text(766., 309., 15., "     bearing    new area", DIM);
    for (i, v) in map.viewpoints.iter().take(5).enumerate() {
        let y = 340. + i as f32 * 32.;
        let ink = ROUTES[i];
        c.disk((778., y - 6.), 12., ink);
        c.text(
            773.,
            y,
            17.,
            &v.id.chars().take(1).collect::<String>(),
            FLOOR,
        );
        let (f, r) = map.pose.local(v.pose.position);
        let angle = if f.hypot(r) < 0.05 {
            (v.pose.heading_deg - map.pose.heading_deg + 180.).rem_euclid(360.) - 180.
        } else {
            r.atan2(f).to_degrees()
        };
        c.text(
            803.,
            y,
            18.,
            &format!("{angle:+4.0}°   {:4.2} m²", v.predicted_new_m2),
            INK,
        );
    }
    if map.viewpoints.is_empty() {
        c.text(766., 342., 17., "No current candidates", DIM);
    }
    c.line((766., 491.), (1000., 491.), 1., HAZE);
    let side_title = match (
        !map.tracked_low_obstacles.is_empty(),
        !map.tactile_obstacles.is_empty(),
    ) {
        (true, true) => "PINS / TOF / BUMP",
        (true, false) => "LANDMARKS / TOF",
        (false, true) => "LANDMARKS / BUMP",
        (false, false) => "LANDMARKS",
    };
    c.text(766., 525., 20., side_title, INK);
    if map.landmarks.is_empty()
        && map.tracked_low_obstacles.is_empty()
        && map.tactile_obstacles.is_empty()
    {
        c.text(766., 557., 17., "No pins yet", DIM);
    }
    let mut row_idx = 0usize;
    for (i, pin) in map.landmarks.iter().take(6).enumerate() {
        let y = 557. + row_idx as f32 * 29.;
        let ink = if pin.keep_out { RED } else { INK };
        c.disk((778., y - 6.), 11., ink);
        c.text(774., y, 16., &(i + 1).to_string(), FLOOR);
        c.text(
            800.,
            y,
            17.,
            &pin.label.chars().take(21).collect::<String>(),
            ink,
        );
        row_idx += 1;
    }
    let mut tracks_shown = 0usize;
    for track in &map.tracked_low_obstacles {
        if row_idx >= 6 {
            break;
        }
        let y = 557. + row_idx as f32 * 29.;
        let badge = format!("T{}", track.id);
        let bw = c.text_width(13., &badge);
        let pill_w = (bw + 10.).max(24.);
        c.rect(766., y - 16., pill_w, 20., TOF_RING);
        c.text(766. + (pill_w - bw) * 0.5, y - 1., 13., &badge, FLOOR);
        let cm = (track.z_m * 100.0).round();
        let label = if track.state == "recheck" {
            format!("ToF low {cm:.0}cm ?")
        } else {
            format!("ToF low {cm:.0}cm")
        };
        c.text(766. + pill_w + 8., y, 17., &label, TOF_RING);
        row_idx += 1;
        tracks_shown += 1;
    }
    let mut tactile_shown = 0usize;
    for obs in &map.tactile_obstacles {
        if row_idx >= 6 {
            break;
        }
        let y = 557. + row_idx as f32 * 29.;
        let badge = format!("B{}", obs.id);
        let bw = c.text_width(13., &badge);
        let pill_w = (bw + 10.).max(24.);
        c.rect(766., y - 16., pill_w, 20., TACTILE_RING);
        c.text(766. + (pill_w - bw) * 0.5, y - 1., 13., &badge, FLOOR);
        let label = format!("Bump {} {}mg", obs.dir, obs.peak_mg);
        c.text(766. + pill_w + 8., y, 17., &label, TACTILE_RING);
        row_idx += 1;
        tactile_shown += 1;
    }
    let more_pins = map.landmarks.len().saturating_sub(6);
    let more_tracks = map.tracked_low_obstacles.len().saturating_sub(tracks_shown);
    let more_tactile = map.tactile_obstacles.len().saturating_sub(tactile_shown);
    if more_pins > 0 || more_tracks > 0 || more_tactile > 0 {
        let mut parts = Vec::new();
        if more_pins > 0 {
            parts.push(format!("+ {more_pins} pins"));
        }
        if more_tracks > 0 {
            parts.push(format!("+ {more_tracks} ToF"));
        }
        if more_tactile > 0 {
            parts.push(format!("+ {more_tactile} bump"));
        }
        c.text(766., 727., 16., &parts.join(" · "), DIM);
    }
    let bar = if ppm > 201. { 0.5 } else { 1.0 };
    c.line((766., 746.), (766. + bar * ppm, 746.), 3., INK);
    for x in [766., 766. + bar * ppm] {
        c.line((x, 741.), (x, 750.), 2., INK);
    }
    c.text(766., 775., 16., &format!("{bar} m    Grid 0.5 m"), DIM);
    canvas.finish()
}
#[cfg(test)]
mod projection_tests {
    use super::super::landmarks::MapPose;
    use super::*;
    #[test]
    fn heading_east_puts_east_on_top_and_south_on_right() {
        let map = SpatialMap {
            revision: 0,
            pose: MapPose {
                heading_deg: 90.,
                ..Default::default()
            },
            min_x_m: -1.,
            min_y_m: -1.,
            cell_m: 1.,
            cols: 2,
            rows: 2,
            cells: vec![FREE; 4],
            pan_deg: Some(0.),
            camera_fov_deg: Some(60.),
            camera_fov_calibrated: true,
            trail: vec![],
            trail_headings_deg: vec![],
            trail_saved_to_disk: false,
            sightings: vec![],
            landmarks: vec![],
            tracked_low_obstacles: vec![],
            invalid_tracked_low_obstacles: 0,
            tactile_obstacles: vec![],
            pose_uncertain: false,
            pose_uncertain_reason: None,
            viewpoints: vec![],
        };
        assert_eq!(
            project(&map, Point::new(1., 0.), 100.),
            (CENTER.0, CENTER.1 - 100.)
        );
        assert_eq!(
            project(&map, Point::new(0., -1.), 100.),
            (CENTER.0 + 100., CENTER.1)
        );
    }

    #[test]
    fn render_png_draws_tracked_low_obstacles_including_overlapping_and_near_rover() {
        use super::super::landmarks::{Landmark, TrackedLowObstacle};
        let base_map = |landmarks: Vec<Landmark>, tracks: Vec<TrackedLowObstacle>| SpatialMap {
            revision: 7,
            pose: MapPose::default(),
            min_x_m: -1.,
            min_y_m: -1.,
            cell_m: 0.1,
            cols: 20,
            rows: 20,
            cells: vec![FREE; 400],
            pan_deg: None,
            camera_fov_deg: None,
            camera_fov_calibrated: false,
            trail: vec![],
            trail_headings_deg: vec![],
            trail_saved_to_disk: false,
            sightings: vec![],
            landmarks,
            tracked_low_obstacles: tracks,
            invalid_tracked_low_obstacles: 0,
            tactile_obstacles: vec![],
            pose_uncertain: false,
            pose_uncertain_reason: None,
            viewpoints: vec![],
        };
        let count_tof_ring_in_viewport = |png: &[u8]| -> usize {
            let img = image::load_from_memory(png).unwrap().to_rgba8();
            let mut n = 0usize;
            for y in 60..780 {
                for x in 22..742 {
                    let p = img.get_pixel(x, y);
                    if p[0] == 217 && p[1] == 119 && p[2] == 6 {
                        n += 1;
                    }
                }
            }
            n
        };

        // 1. Negative control: empty map has ZERO exact TOF_RING pixels in the map viewport.
        let empty_png = render_png(&base_map(vec![], vec![])).unwrap();
        assert_eq!(count_tof_ring_in_viewport(&empty_png), 0);

        // 2. Single track at (0, 0.5) renders exact TOF_RING pixels right near its projected location.
        let tr = TrackedLowObstacle {
            id: 128,
            position: Point::new(0.0, 0.5),
            z_m: 0.06,
            radius_m: 0.12,
            state: "observed".into(),
            hits: 10,
        };
        let single_png = render_png(&base_map(vec![], vec![tr.clone()])).unwrap();
        assert!(count_tof_ring_in_viewport(&single_png) > 100);

        // 3. Concentric with a larger red keep-out pin -> amber badge + leader stays clearly visible!
        let pin = Landmark {
            label: "box".into(),
            position: Point::new(0.0, 0.5),
            radius_m: 0.15,
            keep_out: true,
            visual_only: true,
        };
        let pin_only_png = render_png(&base_map(vec![pin.clone()], vec![])).unwrap();
        let pin_plus_track_png = render_png(&base_map(vec![pin], vec![tr])).unwrap();
        assert_ne!(pin_only_png, pin_plus_track_png);
        assert!(
            count_tof_ring_in_viewport(&pin_plus_track_png) > 100,
            "overlapping track badge must remain visible beside keep-out pin"
        );

        // 4. Close track 0.22 m ahead of rover on a wide 8 m map -> badge remains visible outside rover body!
        let wide_near = SpatialMap {
            revision: 8,
            pose: MapPose::default(),
            min_x_m: -4.,
            min_y_m: -4.,
            cell_m: 0.2,
            cols: 40,
            rows: 40,
            cells: vec![FREE; 1600],
            pan_deg: None,
            camera_fov_deg: None,
            camera_fov_calibrated: false,
            trail: vec![],
            trail_headings_deg: vec![],
            trail_saved_to_disk: false,
            sightings: vec![],
            landmarks: vec![],
            tracked_low_obstacles: vec![TrackedLowObstacle {
                id: 3,
                position: Point::new(0.0, 0.22),
                z_m: 0.05,
                radius_m: 0.06,
                state: "recheck".into(),
                hits: 4,
            }],
            invalid_tracked_low_obstacles: 0,
            tactile_obstacles: vec![],
            pose_uncertain: false,
            pose_uncertain_reason: None,
            viewpoints: vec![],
        };
        let wide_png = render_png(&wide_near).unwrap();
        assert!(
            count_tof_ring_in_viewport(&wide_png) > 100,
            "near-rover track badge on 8 m map must not disappear under rover marker"
        );
    }

    #[test]
    fn render_png_draws_tactile_obstacles_and_pose_uncertain_banner() {
        use super::super::landmarks::TactileObstacle;
        let map = SpatialMap {
            revision: 9,
            pose: MapPose::default(),
            min_x_m: -1.,
            min_y_m: -1.,
            cell_m: 0.1,
            cols: 20,
            rows: 20,
            cells: vec![FREE; 400],
            pan_deg: None,
            camera_fov_deg: None,
            camera_fov_calibrated: false,
            trail: vec![],
            trail_headings_deg: vec![],
            trail_saved_to_disk: false,
            sightings: vec![],
            landmarks: vec![],
            tracked_low_obstacles: vec![],
            invalid_tracked_low_obstacles: 0,
            tactile_obstacles: vec![TactileObstacle {
                id: 2,
                position: Point::new(0.0, 0.35),
                radius_m: 0.08,
                dir: "front".into(),
                peak_mg: 540,
                hits: 1,
            }],
            pose_uncertain: true,
            pose_uncertain_reason: Some("console_lift".into()),
            viewpoints: vec![],
        };
        let png = render_png(&map).unwrap();
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        let mut magenta = 0usize;
        for y in 60..780 {
            for x in 22..742 {
                let p = img.get_pixel(x, y);
                if p[0] == 204 && p[1] == 38 && p[2] == 126 {
                    magenta += 1;
                }
            }
        }
        assert!(
            magenta > 80,
            "expected tactile bump ring & badge pixels in viewport, got {magenta}"
        );

        // Q3: Verify the red POSE UNCERTAIN header banner is rendered in rows 16..44 when
        // pose_uncertain is true, and absent when false.
        let mut certain_map = map.clone();
        certain_map.pose_uncertain = false;
        certain_map.pose_uncertain_reason = None;
        let certain_png = render_png(&certain_map).unwrap();
        let certain_img = image::load_from_memory(&certain_png).unwrap().to_rgba8();
        let count_red_header = |im: &image::RgbaImage| -> usize {
            let mut n = 0usize;
            for y in 16..44 {
                for x in 476..742 {
                    let p = im.get_pixel(x, y);
                    if p[0] == RED[0] && p[1] == RED[1] && p[2] == RED[2] {
                        n += 1;
                    }
                }
            }
            n
        };
        assert_eq!(
            count_red_header(&certain_img),
            0,
            "header must not draw red uncertainty banner when pose_uncertain=false"
        );
        assert!(
            count_red_header(&img) > 1_000,
            "header must draw red POSE UNCERTAIN banner when pose_uncertain=true"
        );
    }
}
