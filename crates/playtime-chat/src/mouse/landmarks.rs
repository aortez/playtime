//! Portable map geometry. World axes are +X right and +Y forward at zero yaw.
//! A positive heading turns clockwise. Keep-outs are independent of LiDAR evidence.
use serde::{Deserialize, Serialize};

pub mod camera;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x_m: f64,
    pub y_m: f64,
}

impl Point {
    pub fn new(x_m: f64, y_m: f64) -> Self {
        Self { x_m, y_m }
    }
    pub fn distance(self, other: Self) -> f64 {
        (self.x_m - other.x_m).hypot(self.y_m - other.y_m)
    }
    pub fn finite(self) -> bool {
        self.x_m.is_finite() && self.y_m.is_finite()
    }
    pub fn segment_distance(self, a: Self, b: Self) -> f64 {
        let dx = b.x_m - a.x_m;
        let dy = b.y_m - a.y_m;
        let d2 = dx * dx + dy * dy;
        if d2 == 0.0 {
            return self.distance(a);
        }
        let t = (((self.x_m - a.x_m) * dx + (self.y_m - a.y_m) * dy) / d2).clamp(0.0, 1.0);
        self.distance(Self::new(a.x_m + t * dx, a.y_m + t * dy))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MapPose {
    #[serde(flatten)]
    pub position: Point,
    #[serde(alias = "yaw_deg")]
    pub heading_deg: f64,
}
impl MapPose {
    /// Local (forward, right) measured from the initial pose of a /path.
    pub fn local(self, p: Point) -> (f64, f64) {
        let (s, c) = self.heading_deg.to_radians().sin_cos();
        let x = p.x_m - self.position.x_m;
        let y = p.y_m - self.position.y_m;
        (x * s + y * c, x * c - y * s)
    }
    pub fn world(self, forward: f64, right: f64) -> Point {
        let (s, c) = self.heading_deg.to_radians().sin_cos();
        Point::new(
            self.position.x_m + forward * s + right * c,
            self.position.y_m + forward * c - right * s,
        )
    }
}

/// A radius is the object's footprint, excluding chassis and tracking margins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Landmark {
    pub label: String,
    #[serde(flatten)]
    pub position: Point,
    pub radius_m: f64,
    pub keep_out: bool,
    pub visual_only: bool,
}

/// Short-lived world-frame obstacle stamped from a physical console IMU bump.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TactileObstacle {
    pub id: u64,
    #[serde(flatten)]
    pub position: Point,
    pub radius_m: f64,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub peak_mg: u16,
    #[serde(default)]
    pub hits: u32,
}
impl TactileObstacle {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.position.finite()
            || self.position.x_m.abs() > 100.0
            || self.position.y_m.abs() > 100.0
            || !(0.0..=2.0).contains(&self.radius_m)
            || self.dir.len() > 24
            || self.dir.chars().any(char::is_control)
        {
            return Err("invalid tactile obstacle");
        }
        Ok(())
    }
}

/// Persistent world-frame low obstacle tracked by `moused` front ToF fusion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackedLowObstacle {
    pub id: u64,
    #[serde(flatten)]
    pub position: Point,
    pub z_m: f64,
    pub radius_m: f64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub hits: u32,
}
impl TrackedLowObstacle {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.position.finite()
            || self.position.x_m.abs() > 100.0
            || self.position.y_m.abs() > 100.0
            || !self.z_m.is_finite()
            || self.z_m.abs() > 2.0
            || !(0.0..=2.0).contains(&self.radius_m)
            || self.state.len() > 32
            || self.state.chars().any(char::is_control)
        {
            return Err("invalid tracked low obstacle");
        }
        Ok(())
    }
}
impl Landmark {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.label.trim().is_empty()
            || self.label.len() > 80
            || self.label.chars().any(char::is_control)
        {
            return Err("expected a short landmark label");
        }
        if !self.position.finite()
            || !(0.0..=2.0).contains(&self.radius_m)
            || (self.keep_out && self.radius_m == 0.0)
        {
            return Err("invalid position or footprint radius");
        }
        Ok(())
    }
    pub fn blocks(&self, start: Point, end: Point, clearance_m: f64) -> bool {
        if !self.keep_out {
            return false;
        }
        let r_eff = self.radius_m + clearance_m;
        let dx = end.x_m - start.x_m;
        let dy = end.y_m - start.y_m;
        let d2 = dx * dx + dy * dy;
        if d2 > 1e-12 {
            let d_start = self.position.distance(start);
            if d_start <= r_eff {
                // Already inside this keep-out's margin: allow moving strictly away from its center
                // so a bad/close pin or pivot drift cannot trap the rover forever.
                let toward =
                    (self.position.x_m - start.x_m) * dx + (self.position.y_m - start.y_m) * dy;
                if toward <= 0.0 && self.position.distance(end) > d_start + 1e-6 {
                    return false;
                }
            }
        }
        self.position.segment_distance(start, end) <= r_eff
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Viewpoint {
    pub id: String,
    pub pose: MapPose,
    /// Absolute world coordinates, ordered from start towards the viewpoint.
    pub path: Vec<Point>,
    pub predicted_new_m2: f64,
}

pub const UNKNOWN: u8 = 0;
pub const FREE: u8 = 1;
pub const OCCUPIED: u8 = 2;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpatialMap {
    pub revision: u64,
    pub pose: MapPose,
    pub min_x_m: f64,
    pub min_y_m: f64,
    pub cell_m: f64,
    pub cols: usize,
    pub rows: usize,
    /// Row major, starting at minimum X and Y. 0 unknown, 1 free, 2 occupied.
    pub cells: Vec<u8>,
    pub pan_deg: Option<f64>,
    pub camera_fov_deg: Option<f64>,
    #[serde(default)]
    pub camera_fov_calibrated: bool,
    pub trail: Vec<Point>,
    #[serde(default)]
    pub trail_headings_deg: Vec<Option<f64>>,
    #[serde(default)]
    pub trail_saved_to_disk: bool,
    #[serde(default)]
    pub sightings: Vec<MapPose>,
    pub viewpoints: Vec<Viewpoint>,
    pub landmarks: Vec<Landmark>,
    #[serde(default)]
    pub tracked_low_obstacles: Vec<TrackedLowObstacle>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub invalid_tracked_low_obstacles: usize,
    #[serde(default)]
    pub tactile_obstacles: Vec<TactileObstacle>,
    #[serde(default)]
    pub pose_uncertain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pose_uncertain_reason: Option<String>,
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
impl SpatialMap {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=1024).contains(&self.rows)
            || !(1..=1024).contains(&self.cols)
            || !(0.005..=1.0).contains(&self.cell_m)
            || !self.min_x_m.is_finite()
            || !self.min_y_m.is_finite()
            || self.cells.len() != self.rows * self.cols
            || self.cells.iter().any(|&v| v > OCCUPIED)
            || !self.pose.heading_deg.is_finite()
            || self.pan_deg.is_some_and(|pan| !pan.is_finite())
            || self
                .camera_fov_deg
                .is_some_and(|fov| !(1.0..180.0).contains(&fov))
            || self.cell(self.pose.position).is_none()
        {
            return Err("invalid map geometry or rover pose");
        }
        if self.landmarks.len() > 128
            || self.tracked_low_obstacles.len() > 128
            || self.tactile_obstacles.len() > 64
            || self.viewpoints.len() > 32
            || self.trail.len() > 4096
            || self.trail.iter().any(|p| !p.finite())
            || self.trail_headings_deg.len() > self.trail.len()
            || self
                .trail_headings_deg
                .iter()
                .flatten()
                .any(|h| !h.is_finite())
            || self.sightings.len() > 64
            || self
                .sightings
                .iter()
                .any(|p| !p.position.finite() || !p.heading_deg.is_finite())
        {
            return Err("invalid map overlays");
        }
        for pin in &self.landmarks {
            pin.validate()?;
        }
        for track in &self.tracked_low_obstacles {
            track.validate()?;
        }
        for obs in &self.tactile_obstacles {
            obs.validate()?;
        }
        for (i, v) in self.viewpoints.iter().enumerate() {
            if v.id.is_empty()
                || v.id.len() > 16
                || self.viewpoints[..i].iter().any(|x| x.id == v.id)
                || !v.pose.position.finite()
                || !v.pose.heading_deg.is_finite()
                || !v.predicted_new_m2.is_finite()
                || v.path.len() > 2048
                || v.path.iter().any(|p| !p.finite())
            {
                return Err("invalid or ambiguous viewpoint");
            }
        }
        Ok(())
    }
    pub fn cell(&self, p: Point) -> Option<u8> {
        let col = ((p.x_m - self.min_x_m) / self.cell_m).floor();
        let row = ((p.y_m - self.min_y_m) / self.cell_m).floor();
        if !(0.0..self.cols as f64).contains(&col) || !(0.0..self.rows as f64).contains(&row) {
            return None;
        }
        self.cells
            .get(row as usize * self.cols + col as usize)
            .copied()
    }
    /// Check every segment, including the one from Mouse to the first point.
    pub fn blocking_pin(&self, path: &[Point], clearance_m: f64) -> Option<&Landmark> {
        let mut prev = self.pose.position;
        for &next in path {
            if let Some(pin) = self
                .landmarks
                .iter()
                .find(|pin| pin.blocks(prev, next, clearance_m))
            {
                return Some(pin);
            }
            prev = next;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clockwise_pose_round_trip_and_swept_footprint() {
        let p = MapPose {
            position: Point::new(1.0, 2.0),
            heading_deg: 90.0,
        };
        let target = p.world(0.6, 0.2);
        assert!(target.distance(Point::new(1.6, 1.8)) < 1e-8);
        let (f, r) = p.local(target);
        assert!((f - 0.6).abs() + (r - 0.2).abs() < 1e-8);
        let pin = Landmark {
            label: "box".into(),
            position: Point::new(1.3, 2.0),
            radius_m: 0.08,
            keep_out: true,
            visual_only: true,
        };
        assert!(pin.blocks(p.position, target, 0.145));
        assert!(!pin.blocks(p.position, p.position, 0.145));
    }

    #[test]
    fn keep_out_allows_strictly_escaping_away_when_already_inside_margin() {
        let pin = Landmark {
            label: "rear_lip".into(),
            position: Point::new(0.0, -0.18),
            radius_m: 0.15,
            keep_out: true,
            visual_only: true,
        };
        let clearance = 0.262;
        let start = Point::new(0.0, 0.0); // distance 0.18 <= 0.412 (inside margin)
        // Moving strictly away (+Y) escapes the keep-out -> allowed.
        assert!(!pin.blocks(start, Point::new(0.0, 0.40), clearance));
        // Diagonal away (+X, +Y) also moves strictly farther at every point -> allowed.
        assert!(!pin.blocks(start, Point::new(0.30, 0.20), clearance));
        // Pure sideways (+X, same Y) starts perpendicular (toward == 0) and strictly increases distance -> allowed.
        assert!(!pin.blocks(start, Point::new(0.30, 0.0), clearance));
        // Moving deeper toward the pin (-Y) -> still blocked.
        assert!(pin.blocks(start, Point::new(0.0, -0.30), clearance));
        // Moving diagonally closer first (+X, -Y) -> still blocked.
        assert!(pin.blocks(start, Point::new(0.20, -0.10), clearance));
        // Stationary zero-length check while inside keep-out -> still blocked.
        assert!(pin.blocks(start, start, clearance));
    }
}
