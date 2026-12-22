//! Small deterministic test room. The planner sees accumulated scans and
//! recorded pins. The camera and physical contact oracle also see the low box.
use super::draw::Canvas;
use super::landmarks::{FREE, OCCUPIED, UNKNOWN, Viewpoint};
use super::spatial::{CLEARANCE, FOV, KEEP_OUT_MARGIN};
use super::*;

pub(super) const CAM_W: u32 = 480;
pub(super) const CAM_H: u32 = 320;
const COLS: usize = 72;
const ROWS: usize = 68;
const RES: f64 = 0.05;
const X0: f64 = -1.8;
const Y0: f64 = -1.15;
const BOX: Point = Point { x_m: 0., y_m: 0.52 };
const BOX_RADIUS: f64 = 0.095;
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
        if self
            .pins
            .iter()
            .any(|p| p.blocks(from, to, CLEARANCE + KEEP_OUT_MARGIN))
        {
            return false;
        }
        samples(from, to).all(|p| {
            let x = ((p.x_m - X0) / RES).floor() as i32;
            let y = ((p.y_m - Y0) / RES).floor() as i32;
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
    fn plan(&self, goal: Point) -> Option<Vec<Point>> {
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
            pan_deg: self.pan_deg,
            camera_fov_deg: FOV,
            trail: self.trail.clone(),
            viewpoints,
            landmarks: self.pins.clone(),
        }
    }
    pub(super) fn pivot(&mut self, deg: f64) -> Value {
        self.pose.heading_deg = (self.pose.heading_deg + deg).rem_euclid(360.);
        self.finish(0., deg)
    }
    pub(super) fn follow(&mut self, points: &[Point]) -> Value {
        if let Some(l) = self.map().blocking_pin(points, CLEARANCE + KEEP_OUT_MARGIN) {
            return json!({"ok":false,"vetoed":true,"reason":"obstacle_veto","blocked_by":l.label});
        }
        let mut from = self.pose.position;
        let mut len = 0.;
        for &p in points {
            if samples(from, p).any(|q| self.solid(q, CLEARANCE)) {
                return json!({"ok":false,"vetoed":true,"reason":"obstacle_veto"});
            }
            if BOX.segment_distance(from, p) <= BOX_RADIUS + CLEARANCE {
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
        self.steps_executed += 1;
        self.revision += 1;
        self.scan();
        json!({"ok":true,"source":"simulated","step_id":self.steps_executed,"stop_reason":"target_reached",
            "pose":self.pose,"travel_cm":len*100.,"gyro_deg":angle,"settled":true,
            "forward_clearance_m":self.forward_clearance_m})
    }

    // Pinhole preview with range-scaled walls, numbered fiducials and a short box.
    // No privileged object labels or bearings are returned with the JPEG/PNG.
    pub(super) fn camera(&self) -> Result<Vec<u8>> {
        let mut img = Canvas::new(CAM_W, CAM_H);
        let horizon = 145. + self.tilt_deg as f32 * 4.;
        let fx = (CAM_W as f64 / 2.) / (FOV.to_radians() / 2.).tan();
        img.rect(0., 0., 480., 320., [230, 235, 239, 255]);
        img.rect(0., horizon, 480., 320., [184, 170, 148, 255]);
        for x in 0..CAM_W {
            let a = ((x as f64 - 240.) / fx).atan();
            let z = self.ray(self.pose, self.pan_deg + a.to_degrees()) * a.cos();
            let y = horizon + (fx * 0.20 / z) as f32;
            let top = horizon - (fx * 0.55 / z) as f32;
            let shade = (196. - z * 27.) as u8;
            img.rect(
                x as f32,
                top,
                1.,
                y - top,
                [shade, shade + 8, shade + 16, 255],
            );
            img.rect(x as f32, y - 5., 1., 5., [69, 85, 94, 255]);
        }
        for (p, label, fill) in TAGS.into_iter().chain([(BOX, "", [204, 43, 36, 255])]) {
            if !self.visible(p) {
                continue;
            }
            let camera = MapPose {
                heading_deg: self.pose.heading_deg + self.pan_deg,
                ..self.pose
            };
            let (f, r) = camera.local(p);
            if f <= 0.09 || r.atan2(f).abs() > FOV.to_radians() / 2. {
                continue;
            }
            let k = (fx / f) as f32;
            let x = 240. + r as f32 * k;
            if label.is_empty() {
                let y = horizon + 0.10 * k;
                let w = k * BOX_RADIUS as f32;
                img.rect(x - w, y, 2. * w, 0.10 * k, fill);
                img.polygon(
                    &[
                        (x - w, y),
                        (x - w * 0.85, y - 0.024 * k),
                        (x + w * 0.85, y - 0.024 * k),
                        (x + w, y),
                    ],
                    [241, 96, 68, 255],
                );
                img.rect(x - w, y + 0.03 * k, 2. * w, 0.012 * k, [255, 223, 171, 255]);
            } else {
                let w = (0.085 * k).clamp(17., 72.);
                img.rect(x - 3., horizon, 6., 0.20 * k, [34, 47, 68, 255]);
                img.rect(
                    x - w - 3.,
                    horizon - w - 3.,
                    2. * w + 6.,
                    2. * w + 6.,
                    [27, 39, 50, 255],
                );
                img.rect(x - w, horizon - w, 2. * w, 2. * w, fill);
                img.text(
                    x - 0.4 * w,
                    horizon + 0.5 * w,
                    1.6 * w,
                    label,
                    [10, 32, 50, 255],
                );
            }
        }
        img.finish().map_err(Into::into)
    }
}
