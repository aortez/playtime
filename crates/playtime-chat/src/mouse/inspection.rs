//! Pose-local camera evidence for the static simulator. Only consumes image
//! pixels and exposure geometry. The contact oracle lives in sim.rs.
use super::contact;
use super::landmarks::{
    Landmark, MapPose, Point,
    camera::{CameraFrame, SquareEstimate},
};
use super::spatial::CLEARANCE;
use super::{PAN_MAX_DEG, PAN_MIN_DEG};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tiny_skia::Pixmap;

// At -20 degrees the near floor is visible across the central 60 degrees.
// A level frame can reveal an obstruction but cannot clear this blind zone.
const NEAR_M: f64 = 0.25;
const MARGIN_M: f64 = 0.025;
const TILT: f64 = -20.;
// Prefer the normal sweep to the overlapping views at the cable limits.
const FLOOR_PANS: [i32; 5] = [0, -60, 60, PAN_MIN_DEG as i32, PAN_MAX_DEG as i32];
const FLOOR_HALF_WIDTH: i32 = 30;

#[derive(Clone, Debug)]
struct Edge {
    p: Point,
    frame_id: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Inspection {
    pose: Option<MapPose>,
    // One-degree bearings relative to the rover. A newer sideways look
    // must not erase a hazard discovered earlier at this pose.
    seen: Vec<bool>,
    // A centimetre grid bounds the number of stored points across sweeps.
    edges: BTreeMap<(i32, i32), Edge>,
    measured: Vec<(Point, f64)>,
}

fn rgb(image: &Pixmap, x: u32, y: u32) -> [u8; 3] {
    let i = (y as usize * image.width() as usize + x as usize) * 4;
    [image.data()[i], image.data()[i + 1], image.data()[i + 2]]
}

fn similar(a: [u8; 3], b: [u8; 3]) -> bool {
    a.into_iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 18)
}

// The test room has a uniform floor. Estimate its colour from a lower
// strip, requiring agreement across the image and contrast above it.
fn floor_colour(image: &Pixmap) -> Option<[u8; 3]> {
    let w = image.width();
    let h = image.height();
    let mut samples: Vec<_> = (0..w).step_by(4).map(|x| rgb(image, x, h - 3)).collect();
    samples.sort_unstable();
    let floor = samples[samples.len() / 2];
    if samples.iter().filter(|&&p| similar(p, floor)).count() * 3 < samples.len() * 2 {
        return None;
    }
    let different = (0..w)
        .step_by(4)
        .filter(|&x| !similar(rgb(image, x, h / 20), floor))
        .count();
    (different * 4 >= samples.len()).then_some(floor)
}

fn in_view(f: CameraFrame, p: Point) -> Option<(u32, u32)> {
    let (x, y, _) = f.project(p, 0.)?;
    (x >= 3. && y >= 3. && x < f.width as f64 - 3. && y < f.height as f64 - 3.)
        .then_some((x as u32, y as u32))
}

// Return a few plausible endpoints in image coordinates. The caller
// must still identify the object and explicitly ask for a measurement.
fn suggested_pixels(
    id: u64,
    frame: CameraFrame,
    image: &Pixmap,
    samples: &mut [(u32, u32, Point)],
) -> Vec<Value> {
    samples.sort_unstable_by_key(|c| c.0);
    let groups = samples.chunk_by(|a, b| b.0 - a.0 <= 9 && a.2.distance(b.2) < 0.035);
    groups
        .filter_map(|group| {
            let &(x, y, _) = group.first()?;
            let &(u, v, _) = group.last()?;
            if u - x < 24 {
                return None;
            }
            let a = [x as f64, y as f64];
            let b = [u as f64, v as f64];
            let [left, right] = contact::refine_edge(image, a, b)?;
            let l = frame.floor_hit(left[0], left[1]).ok()?;
            let r = frame.floor_hit(right[0], right[1]).ok()?;
            frame.square(&l, &r).ok()?;
            Some(json!({
                "frame_id":id,
                "x_px":left[0],"y_px":left[1],
                "x2_px":right[0],"y2_px":right[1]
            }))
        })
        .take(3)
        .collect()
}

impl Inspection {
    pub(super) fn observe(&mut self, id: u64, f: CameraFrame, image: &Pixmap) -> Vec<Value> {
        if self.pose != Some(f.rover) {
            *self = Self {
                pose: Some(f.rover),
                seen: vec![false; 360],
                ..Self::default()
            };
        }
        if image.width() != f.width
            || image.height() != f.height
            || f.width < 8
            || f.height < 8
            || f.tilt_deg > 0.
        {
            return vec![];
        }
        let Some(floor) = floor_colour(image) else {
            return vec![];
        };
        let mut contacts = Vec::new();
        let is_floor = |x, y| similar(rgb(image, x, y), floor);
        // Project each horizontal bearing onto the image. With downward
        // tilt this is a slanted line. A vertical column can miss the foot
        // of an object and project the top corner deep into free space.
        for i in 0..720 {
            let (s, c) = (i as f64 / 2.).to_radians().sin_cos();
            let ray = |d| f.rover.world(d * c, d * s);
            let (Some((x0, y0, _)), Some((x1, y1, _))) =
                (f.project(ray(0.15), 0.), f.project(ray(1.55), 0.))
            else {
                continue;
            };
            if y0 <= y1 || y1 >= f.height as f64 - 3. {
                continue;
            }
            let x_at = |y: u32| {
                let x = x0 + (x1 - x0) * (y as f64 + 0.5 - y0) / (y1 - y0);
                (x >= 2. && x < f.width as f64 - 2.).then_some(x as u32)
            };
            let bottom = f.height - 3;
            let Some(x) = x_at(bottom) else { continue };
            if !is_floor(x, bottom) {
                continue;
            }
            if i % 2 == 0
                && let Some((u, v)) = in_view(f, ray(NEAR_M))
                && in_view(f, ray(1.2)).is_some()
                && is_floor(u, v)
            {
                self.seen[i / 2] = true;
            }
            let mut boundary = None;
            let mut previous = None;
            for y in ((y1.max(1.) as u32)..bottom).rev() {
                let Some(x) = x_at(y) else {
                    break;
                };
                let change = !is_floor(x, y);
                if change && let Some(prev) = previous {
                    boundary = Some((prev, y + 1));
                    break;
                }
                previous = change.then_some(x);
            }
            let Some((x, y)) = boundary else {
                continue;
            };
            let Ok(hit) = f.floor_hit(x as f64 + 0.5, y as f64 + 1.) else {
                continue;
            };
            if hit.range_m > 1.5 {
                continue;
            }
            let p = hit.position;
            let cell = ((100. * p.x_m).round() as i32, (100. * p.y_m).round() as i32);
            self.edges.insert(cell, Edge { p, frame_id: id });
            contacts.push((x, y + 1, p));
        }
        suggested_pixels(id, f, image, &mut contacts)
    }

    /// Preserve the image-derived footprint separately from model-authored
    /// pins. A contact click or a hand-entered pin cannot resolve a shadow.
    pub(super) fn remember_square(&mut self, square: &SquareEstimate) {
        if self.measured.len() == 32 {
            self.measured.remove(0);
        }
        self.measured.push((square.center, square.radius_m));
    }

    fn unresolved<'a>(&'a self, pins: &[Landmark]) -> Vec<&'a Edge> {
        // Allow a millimetre for rounded tool arguments. The original edge
        // remains a hard veto even when the footprint has been recorded.
        let known: Vec<_> = self
            .measured
            .iter()
            .filter(|(center, radius)| {
                pins.iter().any(|l| {
                    l.keep_out && l.position.distance(*center) + radius <= l.radius_m + 0.001
                })
            })
            .collect();
        self.edges
            .values()
            .filter(|edge| {
                !known
                    .iter()
                    .any(|(center, radius)| center.distance(edge.p) <= *radius)
            })
            .collect()
    }

    // Apply the same check when offering a route and immediately before
    // committing it. Nothing supplied by the model can mark a view clear.
    pub(super) fn veto(&self, pose: MapPose, path: &[Point], pins: &[Landmark]) -> Option<Value> {
        let current = self.pose == Some(pose);
        let unresolved = if current {
            self.unresolved(pins)
        } else {
            vec![]
        };
        let mut shadow = None;
        let mut missing = [false; FLOOR_PANS.len()];
        let mut rear = false;
        let mut from = pose.position;
        for &to in path {
            if current
                && let Some((edge, _)) = self
                    .edges
                    .values()
                    .map(|e| (e, e.p.segment_distance(from, to)))
                    .filter(|(_, distance)| *distance <= CLEARANCE + MARGIN_M)
                    .min_by(|(_, a), (_, b)| a.total_cmp(b))
            {
                return Some(blocked(pose, edge, "visual_obstacle"));
            }
            // Seeing the near face alone gives no depth behind it. Avoid
            // the occluded ray until a measured keep-out models its extent.
            if shadow.is_none() {
                shadow = unresolved
                    .iter()
                    .copied()
                    .find(|e| crosses_shadow(pose.position, e.p, from, to));
            }
            // Sweep the chassis width around each path sample. The bearing
            // is always relative to the exposure pose, even after a bend.
            let n = (from.distance(to) / 0.02).ceil().max(1.) as usize;
            for j in 1..=n {
                let t = j as f64 / n as f64;
                let p = Point::new(
                    from.x_m + (to.x_m - from.x_m) * t,
                    from.y_m + (to.y_m - from.y_m) * t,
                );
                let (f, r) = pose.local(p);
                let angle = r.atan2(f).to_degrees();
                let spread = (CLEARANCE / f.hypot(r).max(NEAR_M)).asin().to_degrees();
                for deg in (angle - spread).floor() as i32..=(angle + spread).ceil() as i32 {
                    let i = deg.rem_euclid(360);
                    if current && self.seen[i as usize] {
                        continue;
                    }
                    let signed = (i + 180).rem_euclid(360) - 180;
                    if let Some(i) = FLOOR_PANS
                        .iter()
                        .position(|pan| (signed - pan).abs() <= FLOOR_HALF_WIDTH)
                    {
                        missing[i] = true;
                    } else {
                        rear = true;
                    }
                }
            }
            from = to;
        }
        if let Some(edge) = shadow {
            return Some(blocked(pose, edge, "visual_occlusion"));
        }
        if rear {
            return Some(
                json!({"ok":false,"vetoed":true,"reason":"visual_turn_required",
                "hint":"Part of the route is behind the camera limits. Pivot first, then rescan and replan."}),
            );
        }
        let mut pans: Vec<_> = FLOOR_PANS
            .into_iter()
            .zip(missing)
            .filter_map(|(pan, need)| need.then_some(pan))
            .take(3)
            .collect();
        if pans.is_empty() {
            return None;
        }
        pans.sort_unstable();
        Some(
            json!({"ok":false,"vetoed":true,"reason":"visual_inspection_required",
            "next_tool":"panorama","arguments":{"angles_deg":pans,"tilt_deg":TILT},
            "hint":"Inspect these missing floor views and refresh get_map_image before moving."}),
        )
    }
}

fn blocked(pose: MapPose, edge: &Edge, reason: &str) -> Value {
    let (f, r) = pose.local(edge.p);
    let pan = r.atan2(f).to_degrees().round();
    json!({"ok":false,"vetoed":true,"reason":reason,
        "observed_frame_id":edge.frame_id,"bearing_deg":pan,"range_m":(f.hypot(r)*100.).round()/100.,
        "next_tool":"look","arguments":{"pan_deg":pan.clamp(PAN_MIN_DEG,PAN_MAX_DEG),"tilt_deg":TILT},
        "hint":"Inspect the floor edge. Measure and pin any low obstacle, then refresh the route."})
}

// Distance from a segment to the ray starting at the edge, pointing away
// from the camera. The endpoint at the edge was checked by the direct veto.
fn crosses_shadow(eye: Point, edge: Point, a: Point, b: Point) -> bool {
    let d = eye.distance(edge);
    if d <= 0. {
        return true;
    }
    let (ux, uy) = ((edge.x_m - eye.x_m) / d, (edge.y_m - eye.y_m) / d);
    let local = |p: Point| {
        let (x, y) = (p.x_m - edge.x_m, p.y_m - edge.y_m);
        (x * ux + y * uy, x * uy - y * ux)
    };
    let ((f, r), (g, s)) = (local(a), local(b));
    if (f >= 0. && r.abs() <= CLEARANCE + MARGIN_M) || (g >= 0. && s.abs() <= CLEARANCE + MARGIN_M)
    {
        return true;
    }
    r * s < 0. && f + (g - f) * r / (r - s) >= 0.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mouse::draw::Canvas;

    #[test]
    fn inspect_to_the_side_stop_or_turn_for_an_unreachable_bearing() {
        let pose = MapPose::default();
        let inspection = Inspection::default();
        for side in [-1., 1.] {
            let route = [pose.world(0.18, side * 0.5)];
            let check = inspection.veto(pose, &route, &[]).unwrap();
            let expected = if side < 0. {
                json!([-90, -60, 0])
            } else {
                json!([0, 60, 90])
            };
            assert_eq!(check["arguments"]["angles_deg"], expected);
            let route = [pose.world(0., side * 0.5)];
            let check = inspection.veto(pose, &route, &[]).unwrap();
            assert_eq!(check["reason"], "visual_turn_required");
        }
    }

    #[test]
    fn unknown_floor_cannot_authorize_and_different_colours_work_off_axis() {
        let pose = MapPose {
            position: Point::new(0.8, -0.3),
            heading_deg: 70.,
        };
        let frame = CameraFrame {
            rover: pose,
            camera: pose,
            width: 480,
            height: 320,
            fx: 356.,
            fy: 356.,
            cx: 240.,
            cy: 145.,
            height_m: 0.2,
            tilt_deg: -20.,
        };
        let mut inspection = Inspection::default();
        let goal = pose.world(0.75, 0.22);
        inspection.observe(1, frame, &Pixmap::new(480, 320).unwrap());
        assert_eq!(
            inspection.veto(pose, &[goal], &[]).unwrap()["reason"],
            "visual_inspection_required"
        );
        // A blue block to the right on a pale green floor. There is no
        // simulator state or model classification in this fixture.
        let mut scene = Canvas::new(480, 320);
        scene.rect(0., 0., 480., 320., [196, 214, 181, 255]);
        scene.rect(0., 0., 480., 60., [32, 33, 35, 255]);
        scene.rect(278., 105., 120., 72., [14, 43, 198, 255]);
        let image = Pixmap::decode_png(&scene.finish().unwrap()).unwrap();
        let candidates = inspection.observe(2, frame, &image);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["y_px"], 177.);
        let obstacle = inspection.veto(pose, &[goal], &[]).unwrap();
        assert_eq!(obstacle["reason"], "visual_obstacle");
        assert_eq!(obstacle["observed_frame_id"], 2);
        assert!(obstacle["bearing_deg"].as_f64().unwrap() > 5.);
        let turned = MapPose {
            heading_deg: pose.heading_deg + 5.,
            ..pose
        };
        assert_eq!(
            inspection.veto(turned, &[goal], &[]).unwrap()["reason"],
            "visual_inspection_required"
        );
        assert_eq!(
            inspection.veto(MapPose::default(), &[goal], &[]).unwrap()["reason"],
            "visual_turn_required"
        );
    }
}
