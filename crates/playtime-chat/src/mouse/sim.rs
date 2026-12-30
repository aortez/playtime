//! Small deterministic test room. The planner sees accumulated scans and
//! recorded pins. The camera and physical contact oracle also see the low box.
use super::draw::Canvas;
use super::landmarks::camera::CameraFrame;
use super::landmarks::{FREE, OCCUPIED, UNKNOWN, Viewpoint};
use super::spatial::{CLEARANCE, FOV, KEEP_OUT_MARGIN};
use super::*;

// Keep at most one capture (one frame or a panorama). The PNG is the
// exact input shown to the model, including clipping and occlusion.
#[derive(Clone, Debug)]
pub(super) struct Exposure {
    pub id: u64,
    pub frame: CameraFrame,
    pub png: Vec<u8>,
}

pub(super) const CAM_W: u32 = 480;
pub(super) const CAM_H: u32 = 320;
const COLS: usize = 72;
const ROWS: usize = 68;
const RES: f64 = 0.05;
const X0: f64 = -1.8;
const Y0: f64 = -1.15;
const BOX: Point = Point { x_m: 0., y_m: 0.52 };
const BOX_HALF: f64 = 0.095;
const TAGS: [(Point, &str, [u8; 4]); 3] = [
    (
        Point {
            x_m: -0.94,
            y_m: 0.32,
        },
        "1",
        [248, 181, 35, 255],
    ),
    (
        Point {
            x_m: 1.02,
            y_m: 0.39,
        },
        "2",
        [92, 220, 128, 255],
    ),
    (
        Point {
            x_m: -0.46,
            y_m: 1.20,
        },
        "3",
        [48, 201, 247, 255],
    ),
];
fn cell_center(col: usize, row: usize) -> Point {
    Point::new(X0 + (col as f64 + 0.5) * RES, Y0 + (row as f64 + 0.5) * RES)
}
fn samples(from: Point, to: Point) -> impl Iterator<Item = Point> {
    let n = (from.distance(to) / 0.018).ceil().max(1.) as usize;
    (0..=n).map(move |i| {
        let t = i as f64 / n as f64;
        Point::new(
            from.x_m + (to.x_m - from.x_m) * t,
            from.y_m + (to.y_m - from.y_m) * t,
        )
    })
}
impl SimState {
    fn solid(&self, p: Point, r: f64) -> bool {
        p.x_m.abs() >= 1.65 - r
            || p.y_m <= -1.0 + r
            || p.y_m >= 2.1 - r
            || ((-0.58 - r..=-0.22 + r).contains(&p.x_m)
                && (self.screen_y - r..=self.screen_y + 0.09 + r).contains(&p.y_m))
    }
    fn visible(&self, p: Point) -> bool {
        !samples(self.pose.position, p).any(|a| self.solid(a, 0.))
    }
    fn ray(&self, origin: MapPose, relative: f64) -> f64 {
        let a = relative.to_radians();
        for i in 1..=450 {
            let d = i as f64 * 0.01;
            if self.solid(origin.world(d * a.cos(), d * a.sin()), 0.) {
                return d;
            }
        }
        4.5
    }
    pub(super) fn scan(&mut self) {
        self.cells.resize(COLS * ROWS, UNKNOWN);
        // The scanner has a rear blind sector. The occupied chassis footprint
        // itself is known clear, even where no ray reached the floor.
        for (idx, state) in self.cells.iter_mut().enumerate() {
            if self
                .pose
                .position
                .distance(cell_center(idx % COLS, idx / COLS))
                <= CLEARANCE
            {
                *state = FREE;
            }
        }
        self.forward_clearance_m = f64::INFINITY;
        // Match mouse-sim Mount::mouse() and moused's 15-degree sector centres.
        let sensor = MapPose {
            position: self.pose.world(0.058, 0.),
            ..self.pose
        };
        self.sectors.fill(None);
        for i in -360..360 {
            let bearing = i as f64 * 0.5;
            let angle = bearing.to_radians();
            if (66.0..148.0).contains(&(bearing + 270.).rem_euclid(360.)) {
                continue;
            }
            let range = self.ray(sensor, bearing);
            let sector = ((bearing + 187.5) / 15.).floor() as usize % 24;
            self.sectors[sector] = Some(range.min(self.sectors[sector].unwrap_or(range)));
            if bearing.abs() <= 35. {
                self.forward_clearance_m = self.forward_clearance_m.min(range);
            }
            let p = sensor.world(range * angle.cos(), range * angle.sin());
            for sample in samples(sensor.position, p) {
                let col = ((sample.x_m - X0) / RES).floor() as usize;
                let row = ((sample.y_m - Y0) / RES).floor() as usize;
                if col < COLS && row < ROWS {
                    let state = if self.solid(sample, 0.) {
                        OCCUPIED
                    } else {
                        FREE
                    };
                    let cell = &mut self.cells[row * COLS + col];
                    *cell = (*cell).max(state);
                }
            }
        }
    }

    fn route_clear(&self, from: Point, to: Point) -> bool {
        if !from.x_m.is_finite()
            || !from.y_m.is_finite()
            || !to.x_m.is_finite()
            || !to.y_m.is_finite()
            || from.distance(to) > 10.0
        {
            return false;
        }
        if self
            .pins
            .iter()
            .any(|p| p.blocks(from, to, CLEARANCE + KEEP_OUT_MARGIN))
        {
            return false;
        }
        samples(from, to).all(|p| {
            let xf = ((p.x_m - X0) / RES).floor();
            let yf = ((p.y_m - Y0) / RES).floor();
            if !xf.is_finite()
                || !yf.is_finite()
                || xf < 0.0
                || yf < 0.0
                || xf >= COLS as f64
                || yf >= ROWS as f64
            {
                return false;
            }
            let x = xf as i32;
            let y = yf as i32;
            let d = (CLEARANCE / RES).ceil() as i32;
            for j in y - d..=y + d {
                for i in x - d..=x + d {
                    if i < 0 || i >= COLS as i32 || j < 0 || j >= ROWS as i32 {
                        return false;
                    }
                    let q = cell_center(i as usize, j as usize);
                    if p.distance(q) < CLEARANCE
                        && self.cells[j as usize * COLS + i as usize] != FREE
                    {
                        return false;
                    }
                }
            }
            true
        })
    }

    // Small visibility graph for a single bend or a pair of bends around a pin.
    pub(super) fn plan(&self, goal: Point) -> Option<Vec<Point>> {
        let start = self.pose.position;
        if !(0.05..=1.2).contains(&start.distance(goal)) {
            return None;
        }
        if self.route_clear(start, goal) {
            return Some(vec![goal]);
        }
        let mut paths = vec![];
        let a = (goal.x_m - start.x_m).atan2(goal.y_m - start.y_m);
        for pin in self.pins.iter().filter(|p| p.keep_out) {
            for side in [-1., 1.] {
                let frame = MapPose {
                    position: pin.position,
                    heading_deg: a.to_degrees(),
                };
                let offset = pin.radius_m + CLEARANCE + KEEP_OUT_MARGIN + 0.045;
                let p = frame.world(-offset * 0.7, side * offset);
                let q = frame.world(offset * 0.7, side * offset);
                if [p, q].iter().any(|t| start.distance(*t) > 1.2)
                    || start.distance(p) + p.distance(q) + q.distance(goal) > 2.4
                {
                    continue;
                }
                if self.route_clear(start, p) && self.route_clear(p, q) && self.route_clear(q, goal)
                {
                    paths.push(vec![p, q, goal]);
                }
            }
        }
        paths.into_iter().next()
    }

    pub(super) fn plan_orbit(
        &self,
        center: Point,
        object_radius_m: f64,
        requested_radius_m: Option<f64>,
        clockwise: bool,
    ) -> std::result::Result<Vec<Point>, String> {
        if !center.x_m.is_finite() || !center.y_m.is_finite() {
            return Err("orbit center coordinates must be finite".into());
        }
        if !object_radius_m.is_finite() || object_radius_m < 0.0 {
            return Err("object radius must be finite and non-negative".into());
        }
        const SAMPLES: usize = 10;
        let chord_cos = (std::f64::consts::PI / SAMPLES as f64).cos();
        let min_safe_r =
            ((object_radius_m + CLEARANCE + KEEP_OUT_MARGIN) / chord_cos + 0.002).max(0.24);
        let radius = match requested_radius_m {
            Some(r) if !r.is_finite() || r <= 0.0 => {
                return Err("orbit radius_m must be positive and finite".into());
            }
            Some(r) if r < min_safe_r => {
                return Err(format!(
                    "requested orbit radius {r:.2} m is below minimum safe clearance ({min_safe_r:.2} m)"
                ));
            }
            Some(r) => r,
            None => {
                if min_safe_r > 0.36 {
                    return Err(format!(
                        "object radius {object_radius_m:.2} m requires minimum orbit radius {min_safe_r:.2} m, exceeding single-step default orbit limit"
                    ));
                }
                (object_radius_m + 0.30).clamp(min_safe_r, 0.36)
            }
        };
        let center_dist = self.pose.position.distance(center);
        if !center_dist.is_finite() || center_dist > 1.2 + radius {
            return Err("orbit center is too far for single-step 1.2 m radius limit".into());
        }
        let entry_ang =
            (self.pose.position.y_m - center.y_m).atan2(self.pose.position.x_m - center.x_m);
        let dir_sign = if clockwise { -1.0 } else { 1.0 };
        let mut ring = Vec::with_capacity(SAMPLES + 1);
        for step in 0..=SAMPLES {
            let ang = entry_ang + dir_sign * (step as f64 / SAMPLES as f64) * std::f64::consts::TAU;
            ring.push(Point::new(
                center.x_m + radius * ang.cos(),
                center.y_m + radius * ang.sin(),
            ));
        }
        let mut full = Vec::with_capacity(SAMPLES + 1);
        let entry = ring[0];
        if self.pose.position.distance(entry) > 0.05 {
            full.push(entry);
        }
        full.extend(ring.into_iter().skip(1));

        let mut prev = self.pose.position;
        let mut total = 0.0;
        for &pt in &full {
            if !pt.x_m.is_finite() || !pt.y_m.is_finite() || self.pose.position.distance(pt) > 1.2 {
                return Err("full 360-deg orbit exceeds single-step 1.2 m radius limit".into());
            }
            total += prev.distance(pt);
            prev = pt;
        }
        if total > 2.4 {
            return Err(format!(
                "full 360-deg orbit at radius {radius:.2} m ({total:.2} m) exceeds single-step 2.4 m path limit"
            ));
        }

        // Validate EVERY actual executed segment starting from the current pose (including
        // pose -> ring[1] whenever ring[0] is omitted within 5 cm).
        let mut seg_start = self.pose.position;
        for (idx, &pt) in full.iter().enumerate() {
            if !self.route_clear(seg_start, pt) {
                return Err(if idx == 0 {
                    "orbit entry segment obstructed".into()
                } else {
                    "orbit ring obstructed along segment".into()
                });
            }
            seg_start = pt;
        }
        Ok(full)
    }
    pub(super) fn map(&self) -> SpatialMap {
        let mut viewpoints = Vec::new();
        // Fixed inspection stations provide repeatable goals. No tag locations are leaked.
        for (id, position) in [
            ("A", Point::new(0., 1.05)),
            ("B", Point::new(-0.82, 0.29)),
            ("C", Point::new(0.85, 0.31)),
        ] {
            let Some(path) = self.plan(position) else {
                continue;
            };
            let from = if path.len() > 1 {
                path[path.len() - 2]
            } else {
                self.pose.position
            };
            let heading_deg = (position.x_m - from.x_m)
                .atan2(position.y_m - from.y_m)
                .to_degrees();
            let unseen = self
                .cells
                .iter()
                .enumerate()
                .filter(|(idx, state)| {
                    **state == UNKNOWN
                        && cell_center(idx % COLS, idx / COLS).distance(position) < 0.85
                })
                .count();
            viewpoints.push(Viewpoint {
                id: id.into(),
                pose: MapPose {
                    position,
                    heading_deg,
                },
                path,
                predicted_new_m2: (unseen as f64 * RES * RES * 100.).round() / 100.,
            });
        }
        SpatialMap {
            revision: self.revision,
            pose: self.pose,
            min_x_m: X0,
            min_y_m: Y0,
            cols: COLS,
            rows: ROWS,
            cell_m: RES,
            cells: self.cells.clone(),
            pan_deg: Some(self.pan_deg),
            camera_fov_deg: Some(FOV),
            camera_fov_calibrated: true,
            trail: self.trail.clone(),
            trail_headings_deg: Vec::new(),
            trail_saved_to_disk: false,
            sightings: Vec::new(),
            viewpoints,
            landmarks: self.pins.clone(),
            tracked_low_obstacles: Vec::new(),
            invalid_tracked_low_obstacles: 0,
            tactile_obstacles: Vec::new(),
            pose_uncertain: self.pose_uncertain,
            pose_uncertain_reason: self.pose_uncertain.then(|| "console_lift".to_owned()),
        }
    }
    pub(super) fn pivot(&mut self, deg: f64) -> Value {
        self.pose.heading_deg = (self.pose.heading_deg + deg).rem_euclid(360.);
        let mut res = self.finish(0., deg);
        res["move"] = json!(format!("pivot:{deg:.1}"));
        res
    }
    pub(super) fn reverse(&mut self, dist_m: f64) -> Value {
        let target = self.pose.world(-dist_m, 0.);
        if let Some(l) = self
            .map()
            .blocking_pin(&[target], CLEARANCE + KEEP_OUT_MARGIN)
        {
            return json!({"ok":false,"vetoed":true,"reason":"obstacle_veto","blocked_by":l.label});
        }
        let from = self.pose.position;
        if samples(from, target).any(|q| self.solid(q, CLEARANCE)) {
            return json!({"ok":false,"vetoed":true,"reason":"obstacle_veto"});
        }
        if samples(from, target).any(|q| {
            let x = ((q.x_m - BOX.x_m).abs() - BOX_HALF).max(0.);
            let y = ((q.y_m - BOX.y_m).abs() - BOX_HALF).max(0.);
            x.hypot(y) <= CLEARANCE
        }) {
            return json!({"ok":false,"reason":"simulated_contact","settled":true});
        }
        self.pose.position = target;
        self.trail.push(target);
        self.trail.drain(..self.trail.len().saturating_sub(200));
        let mut res = self.finish(dist_m, 0.);
        res["move"] = json!(format!("reverse:{dist_m:.3}"));
        res
    }
    pub(super) fn visual_check(&self, points: &[Point]) -> Option<Value> {
        let mut veto = self.inspection.veto(self.pose, points, &self.pins)?;
        if self.camera_mount == CameraMount::Fixed {
            // Preserve any observed hazard, but never prescribe an impossible sweep
            // or substitute a chassis turn for the unavailable view.
            if let Some(fields) = veto.as_object_mut() {
                fields.remove("next_tool");
                fields.remove("arguments");
            }
            if matches!(
                veto["reason"].as_str(),
                Some("visual_inspection_required" | "visual_turn_required")
            ) {
                veto["reason"] = json!("visual_coverage_unavailable");
            }
            veto["hint"] =
                json!("Stay parked. The fixed forward view cannot establish a clear route.");
        }
        Some(veto)
    }

    pub(super) fn follow(&mut self, points: &[Point]) -> Value {
        if let Some(l) = self.map().blocking_pin(points, CLEARANCE + KEEP_OUT_MARGIN) {
            return json!({"ok":false,"vetoed":true,"reason":"obstacle_veto","blocked_by":l.label});
        }
        if let Some(blocked) = self.visual_check(points) {
            return blocked;
        }
        let mut from = self.pose.position;
        let mut len = 0.;
        for &p in points {
            if samples(from, p).any(|q| self.solid(q, CLEARANCE)) {
                return json!({"ok":false,"vetoed":true,"reason":"obstacle_veto"});
            }
            if samples(from, p).any(|q| {
                let x = ((q.x_m - BOX.x_m).abs() - BOX_HALF).max(0.);
                let y = ((q.y_m - BOX.y_m).abs() - BOX_HALF).max(0.);
                x.hypot(y) <= CLEARANCE
            }) {
                return json!({"ok":false,"reason":"simulated_contact","settled":true});
            }
            len += from.distance(p);
            from = p;
        }
        let old = self.pose.heading_deg;
        for &p in points {
            self.pose.heading_deg = (p.x_m - self.pose.position.x_m)
                .atan2(p.y_m - self.pose.position.y_m)
                .to_degrees()
                .rem_euclid(360.);
            self.pose.position = p;
            self.trail.push(p);
            self.scan();
        }
        self.trail.drain(..self.trail.len().saturating_sub(200));
        self.finish(
            len,
            (self.pose.heading_deg - old + 180.).rem_euclid(360.) - 180.,
        )
    }
    fn finish(&mut self, len: f64, angle: f64) -> Value {
        self.frames.clear();
        self.inspection = Default::default();
        self.steps_executed += 1;
        self.revision += 1;
        self.scan();
        json!({"ok":true,"source":"simulated","step_id":self.steps_executed,"stop_reason":"target_reached",
            "pose":self.pose,"travel_cm":len*100.,"gyro_deg":angle,"settled":true,
            "forward_clearance_m":self.forward_clearance_m})
    }

    // Fixed, rectified simulator optics. No physical calibration is implied.
    pub(super) fn optics(&self) -> CameraFrame {
        let f = CAM_W as f64 / 2. / (FOV.to_radians() / 2.).tan();
        CameraFrame {
            width: CAM_W,
            height: CAM_H,
            fx: f,
            fy: f,
            cx: CAM_W as f64 / 2.,
            cy: 145.,
            height_m: 0.20,
            rover: self.pose,
            camera: MapPose {
                heading_deg: self.pose.heading_deg + self.pan_deg,
                ..self.pose
            },
            tilt_deg: self.tilt_deg,
        }
    }

    pub(super) fn camera(&self, frame: CameraFrame) -> Result<Vec<u8>> {
        let mut img = Canvas::new(CAM_W, CAM_H);
        let horizon = frame.cy + frame.fy * frame.tilt_deg.to_radians().tan();
        img.rect(0., 0., CAM_W as f32, CAM_H as f32, [230, 235, 239, 255]);
        img.rect(
            0.,
            horizon as f32,
            CAM_W as f32,
            CAM_H as f32,
            [184, 170, 148, 255],
        );

        // Draw room and screen walls in layer order. All geometry, including
        // the visible floor edge of the box, uses the same exposure.
        let rectangle = |l, b, r, t| {
            [
                Point::new(l, b),
                Point::new(r, b),
                Point::new(r, t),
                Point::new(l, t),
            ]
        };
        for (walls, inside) in [
            (rectangle(-1.65, -1., 1.65, 2.1), true),
            (
                rectangle(-0.58, self.screen_y, -0.22, self.screen_y + 0.09),
                false,
            ),
        ] {
            for (i, &a) in walls.iter().enumerate() {
                let b = walls[(i + 1) % 4];
                if !inside && !faces_camera(frame, a, b) {
                    continue;
                }
                let shade = if inside { 135 } else { 171 } + (i % 2) as u8 * 10;
                face(
                    &mut img,
                    frame,
                    a,
                    b,
                    0.,
                    0.75,
                    [shade, shade + 8, shade + 16, 255],
                );
                face(&mut img, frame, a, b, 0., 0.025, [69, 85, 94, 255]);
            }
        }

        for (p, label, fill) in TAGS {
            if !self.visible(p) {
                continue;
            }
            let Some((x, y, d)) = frame.project(p, 0.2) else {
                continue;
            };
            if d <= 0.06 || x < 0. || x >= CAM_W as f64 {
                continue;
            }
            let (x, y) = (x as f32, y as f32);
            let w = (0.085 * frame.fx / d).clamp(17., 72.) as f32;
            if let Some((u, v, _)) = frame.project(p, 0.) {
                img.line((x, y), (u as f32, v as f32), 6., [34, 47, 68, 255]);
            }
            img.rect(
                x - w - 3.,
                y - w - 3.,
                2. * w + 6.,
                2. * w + 6.,
                [27, 39, 50, 255],
            );
            img.rect(x - w, y - w, 2. * w, 2. * w, fill);
            img.text(x - 0.4 * w, y + 0.5 * w, 1.6 * w, label, [10, 32, 50, 255]);
        }
        if self.visible(BOX) {
            let base = rectangle(
                BOX.x_m - BOX_HALF,
                BOX.y_m - BOX_HALF,
                BOX.x_m + BOX_HALF,
                BOX.y_m + BOX_HALF,
            );
            for (i, &a) in base.iter().enumerate() {
                let b = base[(i + 1) % 4];
                if !faces_camera(frame, a, b) {
                    continue;
                }
                let color = if i % 2 == 0 {
                    [204, 43, 36, 255]
                } else {
                    [159, 32, 31, 255]
                };
                face(&mut img, frame, a, b, 0., 0.1, color);
                face(&mut img, frame, a, b, 0.058, 0.07, [255, 223, 171, 255]);
            }
            let top = frame.project_face(&base.map(|p| (p, 0.1)));
            if top.len() >= 3 {
                img.polygon(&top, [241, 96, 68, 255]);
            }
        }
        img.finish().map_err(Into::into)
    }

    /// Deterministic 8x8 front VL53L7CX depth grid (45° x 45° FoV, 130 mm high,
    /// pitched 5.9° down, 95 mm ahead of turn center) for offline survey tests.
    /// Sees both full-height walls/screen (`raised`) and the below-LiDAR low box (`low`).
    pub(super) fn depth_frame(&self) -> ([[u16; 8]; 8], [[&'static str; 8]; 8]) {
        const SENSOR_Z_M: f64 = 0.130;
        const PITCH_DOWN_RAD: f64 = 5.9 * std::f64::consts::PI / 180.0;
        const FOV_RAD: f64 = 45.0 * std::f64::consts::PI / 180.0;
        const MAX_RANGE_M: f64 = 2.6;
        const BOX_H_M: f64 = 0.10;

        let origin = MapPose {
            position: self.pose.world(0.095, 0.0),
            ..self.pose
        };
        let mut raw_mm = [[0u16; 8]; 8];
        let mut kinds = [["none"; 8]; 8];

        for row in 0..8usize {
            // Row 0 is top (shallowest downward angle), row 7 is bottom (nearest floor).
            let v_frac = (row as f64 + 0.5) / 8.0 - 0.5;
            let down_ang = PITCH_DOWN_RAD + v_frac * FOV_RAD;
            let cos_v = down_ang.cos();
            let sin_v = down_ang.sin();
            for col in 0..8usize {
                let h_frac = (col as f64 + 0.5) / 8.0 - 0.5;
                let yaw_rel = h_frac * FOV_RAD;
                let (sin_h, cos_h) = yaw_rel.sin_cos();

                let mut hit_dist = None;
                let mut hit_kind = "none";
                for step_i in 6..=260 {
                    let s = step_i as f64 * 0.01;
                    if s > MAX_RANGE_M {
                        break;
                    }
                    let horiz = s * cos_v;
                    let z = SENSOR_Z_M - s * sin_v;
                    let pt = origin.world(horiz * cos_h, horiz * sin_h);
                    if self.solid(pt, 0.0) {
                        hit_dist = Some(s);
                        hit_kind = "raised";
                        break;
                    }
                    if (0.0..=BOX_H_M).contains(&z)
                        && (pt.x_m - BOX.x_m).abs() <= BOX_HALF
                        && (pt.y_m - BOX.y_m).abs() <= BOX_HALF
                    {
                        hit_dist = Some(s);
                        hit_kind = "low";
                        break;
                    }
                    if z <= 0.0 {
                        hit_dist = Some(s);
                        hit_kind = "floor";
                        break;
                    }
                }
                if let Some(d) = hit_dist {
                    raw_mm[row][col] = (d * 1000.0).round().clamp(1.0, 4000.0) as u16;
                    kinds[row][col] = hit_kind;
                }
            }
        }
        (raw_mm, kinds)
    }
}

fn faces_camera(frame: CameraFrame, a: Point, b: Point) -> bool {
    let eye = frame.camera.position;
    (b.x_m - a.x_m) * (eye.y_m - a.y_m) < (b.y_m - a.y_m) * (eye.x_m - a.x_m)
}

fn face(
    img: &mut Canvas,
    frame: CameraFrame,
    a: Point,
    b: Point,
    lo: f64,
    hi: f64,
    color: [u8; 4],
) {
    let poly = frame.project_face(&[(a, lo), (b, lo), (b, hi), (a, hi)]);
    if poly.len() >= 3 {
        img.polygon(&poly, color);
    }
}
