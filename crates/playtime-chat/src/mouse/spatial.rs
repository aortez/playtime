//! Spatial tools for the Mouse profile. Candidates belong to the snapshot presented to the model.
use super::*;
use landmarks::{FREE, OCCUPIED, TactileObstacle, TrackedLowObstacle, UNKNOWN, Viewpoint};
use serde::{Deserialize, Serialize};

pub(super) const CLEARANCE: f64 = 0.145 + 0.022;
pub(super) const KEEP_OUT_MARGIN: f64 = 0.095; // Allow for the Pi's corner blending radius.
pub(super) const FOV: f64 = 68.; // Synthetic lens, never used for live coverage.

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(deny_unknown_fields)]
struct Waypoint {
    dx_m: f64,
    dy_m: f64,
}
impl Waypoint {
    fn world(self, p: MapPose) -> Point {
        p.world(self.dx_m, self.dy_m)
    }
}
fn validate_path(path: &[Waypoint]) -> Result<()> {
    if !(1..=12).contains(&path.len()) {
        return Err("expected 1 to 12 waypoints".into());
    }
    let mut prev = (0., 0.);
    let mut len = 0.;
    for pt in path {
        let dist = (pt.dx_m - prev.0).hypot(pt.dy_m - prev.1);
        if !dist.is_finite() || dist < 0.05 || pt.dx_m.hypot(pt.dy_m) > 1.2 {
            return Err(
                "each segment must be at least 0.05 m and within 1.2 m of the start".into(),
            );
        }
        len += dist;
        prev = (pt.dx_m, pt.dy_m);
    }
    if len > 2.4 {
        return Err("path exceeds 2.4 m".into());
    }
    Ok(())
}
#[derive(Deserialize)]
struct PiGrid {
    cols: usize,
    rows: usize,
    min_x_m: f64,
    min_y_m: f64,
    cell_m: f64,
    cells: String,
}
#[derive(Deserialize)]
struct PiTrailPose {
    x_m: f64,
    y_m: f64,
    #[serde(default)]
    heading_deg: Option<f64>,
}
#[derive(Deserialize)]
struct PiMap {
    revision: u64,
    pose: MapPose,
    trail: Vec<PiTrailPose>,
    #[serde(default)]
    trail_saved_to_disk: Option<bool>,
    grid: PiGrid,
    landmarks: Vec<PiPin>,
    #[serde(default)]
    tracked_low_obstacles: Vec<Value>,
    #[serde(default)]
    tactile_obstacles: Vec<Value>,
    #[serde(default)]
    pose_uncertain: bool,
    #[serde(default)]
    pose_uncertain_reason: Option<String>,
}
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in s.chars().filter(|c| !c.is_control()) {
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}
fn parse_pi_tracked_low(v: &Value) -> Option<TrackedLowObstacle> {
    let obj = v.as_object()?;
    let id = obj.get("id")?.as_u64()?;
    let x_m = obj.get("x_m")?.as_f64()?;
    let y_m = obj.get("y_m")?.as_f64()?;
    let z_m = match obj.get("z_m") {
        None => 0.0,
        Some(v) => v.as_f64()?,
    };
    let radius_m = match obj.get("radius_m") {
        None => 0.09,
        Some(v) => v.as_f64()?,
    };
    let state_raw = match obj.get("state") {
        None => "",
        Some(v) => v.as_str()?,
    };
    let hits = match obj.get("hits") {
        None => 0,
        Some(v) => u32::try_from(v.as_u64()?).ok()?,
    };
    let pos = Point::new(x_m, y_m);
    if !pos.finite()
        || x_m.abs() > 100.0
        || y_m.abs() > 100.0
        || !z_m.is_finite()
        || z_m.abs() > 2.0
        || !radius_m.is_finite()
    {
        return None;
    }
    Some(TrackedLowObstacle {
        id,
        position: pos,
        z_m,
        radius_m: radius_m.clamp(0.03, 2.0),
        state: truncate_utf8_bytes(state_raw, 32),
        hits,
    })
}
fn parse_pi_tactile_obstacle(v: &Value) -> Option<TactileObstacle> {
    let obj = v.as_object()?;
    let id = obj.get("id")?.as_u64()?;
    let x_m = obj.get("x_m")?.as_f64()?;
    let y_m = obj.get("y_m")?.as_f64()?;
    let radius_m = match obj.get("radius_m") {
        None => 0.08,
        Some(v) => v.as_f64()?,
    };
    let dir_raw = match obj.get("dir") {
        None => "bump",
        Some(v) => v.as_str()?,
    };
    let peak_mg = obj
        .get("peak_mg")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u64::from(u16::MAX)) as u16;
    let hits = obj
        .get("hits")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .min(u64::from(u32::MAX)) as u32;
    let pos = Point::new(x_m, y_m);
    if !pos.finite() || x_m.abs() > 100.0 || y_m.abs() > 100.0 || !radius_m.is_finite() {
        return None;
    }
    let dir = truncate_utf8_bytes(dir_raw.trim(), 24);
    Some(TactileObstacle {
        id,
        position: pos,
        radius_m: radius_m.clamp(0.03, 1.0),
        dir: if dir.is_empty() { "bump".into() } else { dir },
        peak_mg,
        hits,
    })
}
#[derive(Deserialize)]
struct PiPin {
    name: String,
    x_m: f64,
    y_m: f64,
    low_obstacle: bool,
    #[serde(default)]
    kind: String,
    radius_m: f64,
}
#[derive(Deserialize)]
struct PiViews {
    revision: u64,
    pose: MapPose,
    viewpoints: Vec<PiView>,
}
#[derive(Deserialize)]
struct PiView {
    id: String,
    pose: MapPose,
    path_world: Vec<[f64; 2]>,
    predicted_unknown_m2: f64,
}

fn yaw_error(a: f64, b: f64) -> f64 {
    (a - b + 180.).rem_euclid(360.) - 180.
}

fn pi_map(m: PiMap, v: PiViews) -> Result<SpatialMap> {
    if m.revision != v.revision
        || m.pose.position.distance(v.pose.position) > 0.01
        || yaw_error(m.pose.heading_deg, v.pose.heading_deg).abs() > 1.0
    {
        return Err("map changed during capture".into());
    }
    let g = m.grid;
    let cells = g
        .cells
        .bytes()
        .map(|ch| match ch {
            b'?' => Ok(UNKNOWN),
            b'.' => Ok(FREE),
            b'#' => Ok(OCCUPIED),
            _ => Err("invalid occupancy cell"),
        })
        .collect::<std::result::Result<Vec<u8>, _>>()?;
    let mut trail = Vec::with_capacity(m.trail.len());
    let mut trail_headings_deg = Vec::with_capacity(m.trail.len());
    for tp in m.trail {
        trail.push(Point::new(tp.x_m, tp.y_m));
        trail_headings_deg.push(tp.heading_deg.filter(|h| h.is_finite()));
    }
    let mut tracked_low_obstacles = Vec::new();
    let mut invalid_tracked_low_obstacles = 0usize;
    for raw in m.tracked_low_obstacles.iter().take(128) {
        if let Some(track) = parse_pi_tracked_low(raw) {
            tracked_low_obstacles.push(track);
        } else {
            invalid_tracked_low_obstacles += 1;
        }
    }
    let mut tactile_obstacles = Vec::new();
    for raw in m.tactile_obstacles.iter().take(64) {
        if let Some(obs) = parse_pi_tactile_obstacle(raw) {
            tactile_obstacles.push(obs);
        }
    }
    let pose_uncertain_reason = m
        .pose_uncertain_reason
        .as_deref()
        .map(|s| truncate_utf8_bytes(s.trim(), 48))
        .filter(|s| !s.is_empty());
    let map = SpatialMap {
        revision: m.revision,
        pose: m.pose,
        pan_deg: None,
        camera_fov_deg: None,
        camera_fov_calibrated: false,
        min_x_m: g.min_x_m,
        min_y_m: g.min_y_m,
        cell_m: g.cell_m,
        cols: g.cols,
        rows: g.rows,
        cells,
        trail,
        trail_headings_deg,
        trail_saved_to_disk: m.trail_saved_to_disk.unwrap_or(false),
        sightings: Vec::new(),
        landmarks: m
            .landmarks
            .into_iter()
            .map(|p| Landmark {
                label: p.name,
                position: Point::new(p.x_m, p.y_m),
                radius_m: p.radius_m,
                keep_out: p.low_obstacle,
                visual_only: p.low_obstacle || p.kind == "visual",
            })
            .collect(),
        tracked_low_obstacles,
        invalid_tracked_low_obstacles,
        tactile_obstacles,
        pose_uncertain: m.pose_uncertain,
        pose_uncertain_reason,
        viewpoints: v
            .viewpoints
            .into_iter()
            .map(|p| Viewpoint {
                id: p.id,
                pose: p.pose,
                path: p
                    .path_world
                    .into_iter()
                    .map(|[x, y]| Point::new(x, y))
                    .collect(),
                predicted_new_m2: p.predicted_unknown_m2,
            })
            .collect(),
    };
    map.validate()?;
    Ok(map)
}

pub(super) fn veto(reason: &str) -> Value {
    json!({"ok":false,"vetoed":true,"reason":reason})
}

fn parse_opt_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("{key} must be a boolean").into()),
    }
}

fn is_consistent_idle(status: &Value) -> bool {
    status["mode"] == "idle" && status.get("active_step_id").is_none_or(Value::is_null)
}

fn is_consistent_manual_drive(status: &Value) -> bool {
    status["mode"] == "drive" && status.get("active_step_id").is_none_or(Value::is_null)
}

fn consistent_active_step_id(status: &Value) -> Option<u64> {
    if matches!(status["mode"].as_str(), Some("step" | "settling")) {
        status["active_step_id"].as_u64()
    } else {
        None
    }
}

fn parse_bounded_coord(raw: &str, max_abs: f64) -> Option<i64> {
    let val: f64 = raw.trim().parse().ok()?;
    if !val.is_finite() || val.abs() > max_abs {
        return None;
    }
    Some((val * 10_000.0).round() as i64)
}

/// Normalize supported `moused` route specs (`waypoint:X,Y`, `path:X,Y;...`, `path:N(X,Y;...)`,
/// `forward:M`, `pivot:DEG`) so unchanged multi-waypoint planner/completion specs match reliably
/// while rejecting unknown, non-finite, out-of-range, truncated (`;...`), or malformed strings.
fn canonical_move_spec(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if let Some(rest) = trimmed.strip_prefix("path:") {
        let body = if let Some((count_s, paren)) = rest.split_once('(') {
            let count: usize = count_s.parse().ok()?;
            let inner = paren.strip_suffix(')')?;
            if !(1..=12).contains(&count) || inner.is_empty() || inner.contains("...") {
                return None;
            }
            let seg_count = inner.split(';').filter(|s| !s.trim().is_empty()).count();
            if seg_count != count {
                return None;
            }
            inner
        } else {
            if rest.is_empty() || rest.contains("...") {
                return None;
            }
            rest
        };
        let mut pts = Vec::new();
        for pair in body.split(';') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let (x_s, y_s) = pair.split_once(',')?;
            let nx = parse_bounded_coord(x_s, 10.0)?;
            let ny = parse_bounded_coord(y_s, 10.0)?;
            pts.push(format!("{nx},{ny}"));
        }
        if !(1..=12).contains(&pts.len()) {
            return None;
        }
        Some(format!("path:{}", pts.join(";")))
    } else if let Some(rest) = trimmed.strip_prefix("waypoint:") {
        let (x_s, y_s) = rest.split_once(',')?;
        let nx = parse_bounded_coord(x_s, 10.0)?;
        let ny = parse_bounded_coord(y_s, 10.0)?;
        Some(format!("waypoint:{nx},{ny}"))
    } else if let Some(rest) = trimmed.strip_prefix("forward:") {
        let nm = parse_bounded_coord(rest, 10.0)?;
        (nm > 0).then(|| format!("forward:{nm}"))
    } else if let Some(rest) = trimmed.strip_prefix("pivot:") {
        let nd = parse_bounded_coord(rest, 360.0)?;
        Some(format!("pivot:{nd}"))
    } else {
        None
    }
}

/// Extract a single canonical route signature from the accepted motion response, verifying that
/// all present route strings (`move`, `plan.move_spec`, and matching `status.active_move`) agree.
fn accepted_route_signature(resp: &Value, plan: Option<&Value>, initial_id: u64) -> Option<String> {
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(m) = resp.get("move").filter(|v| !v.is_null()) {
        candidates.push(m.as_str()?);
    }
    if let Some(m) = plan
        .and_then(|p| p.get("move_spec"))
        .filter(|v| !v.is_null())
    {
        candidates.push(m.as_str()?);
    }
    if resp["status"]["active_step_id"] == initial_id
        && let Some(m) = resp["status"].get("active_move").filter(|v| !v.is_null())
    {
        candidates.push(m.as_str()?);
    }
    let first = canonical_move_spec(candidates.first()?)?;
    for &raw in &candidates[1..] {
        if canonical_move_spec(raw)? != first {
            return None;
        }
    }
    Some(first)
}
enum Route {
    Pivot(f64),
    Path {
        points: Vec<Waypoint>,
        truncated: bool,
    },
}

const MAX_VIEWPOINT_STEP_RADIUS_M: f64 = 1.18;
const MAX_VIEWPOINT_STEP_LEN_M: f64 = 2.35;
const MIN_VIEWPOINT_SEG_M: f64 = 0.055;
const MAX_VIEWPOINT_PTS: usize = 12;

/// Clip a rover-local polyline to a single-step-safe prefix (within `MAX_VIEWPOINT_STEP_RADIUS_M`,
/// `MAX_VIEWPOINT_STEP_LEN_M`, and `MAX_VIEWPOINT_PTS`) while dropping sub-5.5 cm micro-segments.
fn clip_and_simplify_local_path(raw_local: &[(f64, f64)]) -> (Vec<Waypoint>, bool) {
    let mut clipped: Vec<(f64, f64)> = Vec::with_capacity(raw_local.len());
    let mut prev = (0.0_f64, 0.0_f64);
    let mut acc_len = 0.0_f64;
    let mut truncated = false;

    for &(cx, cy) in raw_local {
        if !cx.is_finite() || !cy.is_finite() {
            return (Vec::new(), false);
        }
        let dx = cx - prev.0;
        let dy = cy - prev.1;
        let seg_len = dx.hypot(dy);
        if seg_len < 1e-6 {
            continue;
        }
        let rad = cx.hypot(cy);
        let over_rad = rad > MAX_VIEWPOINT_STEP_RADIUS_M;
        let over_len = acc_len + seg_len > MAX_VIEWPOINT_STEP_LEN_M;
        if over_rad || over_len {
            let mut t = 1.0_f64;
            if over_len {
                t = t.min(((MAX_VIEWPOINT_STEP_LEN_M - acc_len) / seg_len).clamp(0.0, 1.0));
            }
            if over_rad {
                // Solve |prev + t * (cur - prev)|^2 = R^2 with |prev| <= R < |cur|.
                let a = dx * dx + dy * dy;
                let b = 2.0 * (prev.0 * dx + prev.1 * dy);
                let c = prev.0 * prev.0 + prev.1 * prev.1
                    - MAX_VIEWPOINT_STEP_RADIUS_M * MAX_VIEWPOINT_STEP_RADIUS_M;
                let disc = (b * b - 4.0 * a * c).max(0.0);
                let t_rad = ((-b + disc.sqrt()) / (2.0 * a)).clamp(0.0, 1.0);
                t = t.min(t_rad);
            }
            let px = prev.0 + t * dx;
            let py = prev.1 + t * dy;
            if (px - prev.0).hypot(py - prev.1) >= 1e-4 {
                clipped.push((px, py));
            }
            truncated = true;
            break;
        }
        clipped.push((cx, cy));
        acc_len += seg_len;
        prev = (cx, cy);
    }

    let mut simplified: Vec<(f64, f64)> = Vec::with_capacity(clipped.len().min(MAX_VIEWPOINT_PTS));
    let mut last_emitted = (0.0_f64, 0.0_f64);
    for (idx, &(px, py)) in clipped.iter().enumerate() {
        let is_last = idx + 1 == clipped.len();
        let d = (px - last_emitted.0).hypot(py - last_emitted.1);
        if d >= MIN_VIEWPOINT_SEG_M {
            if simplified.len() == MAX_VIEWPOINT_PTS {
                truncated = true;
                break;
            }
            simplified.push((px, py));
            last_emitted = (px, py);
        } else if is_last && !simplified.is_empty() {
            let prior = if simplified.len() >= 2 {
                simplified[simplified.len() - 2]
            } else {
                (0.0, 0.0)
            };
            if (px - prior.0).hypot(py - prior.1) >= MIN_VIEWPOINT_SEG_M {
                *simplified.last_mut().unwrap() = (px, py);
            }
        }
    }

    let points = simplified
        .into_iter()
        .map(|(dx_m, dy_m)| Waypoint {
            dx_m: round_mm(dx_m),
            dy_m: round_mm(dy_m),
        })
        .collect();
    (points, truncated)
}

// The same limits drive both what the model sees and what it can request.
fn candidate_route(m: &SpatialMap, v: &Viewpoint) -> Result<Route> {
    if v.pose.position.distance(m.pose.position) < 0.05 {
        let angle = yaw_error(v.pose.heading_deg, m.pose.heading_deg);
        if !(5.0..=90.).contains(&angle.abs()) {
            return Err("pivot_exceeds_step_limit".into());
        }
        return Ok(Route::Pivot(angle));
    }
    if v.path
        .last()
        .is_none_or(|p| p.distance(v.pose.position) > 0.04)
    {
        return Err("invalid_viewpoint_route".into());
    }
    let mut raw_local = Vec::with_capacity(v.path.len());
    for (i, &p) in v.path.iter().enumerate() {
        if i == 0 && p.distance(m.pose.position) < 0.05 {
            continue;
        }
        raw_local.push(m.pose.local(p));
    }
    let (points, truncated) = clip_and_simplify_local_path(&raw_local);
    validate_path(&points)?;
    Ok(Route::Path { points, truncated })
}

const MAX_ROUTE_WAYPOINTS: usize = 32;

fn round_mm(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round_tenth(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn trail_pose_json(p: Point, heading_deg: Option<f64>) -> Value {
    let mut obj = json!({
        "x_m": round_mm(p.x_m),
        "y_m": round_mm(p.y_m),
    });
    if let Some(h) = heading_deg.filter(|h| h.is_finite()) {
        obj["heading_deg"] = json!(round_tenth(h));
    }
    obj
}

fn rdp_mark(pts: &[Point], start: usize, end: usize, eps: f64, keep: &mut [bool]) {
    if end <= start + 1 {
        return;
    }
    let a = pts[start];
    let b = pts[end];
    let mut best_idx = None;
    let mut best_dist = eps;
    for (idx, &p) in pts.iter().enumerate().take(end).skip(start + 1) {
        let d = p.segment_distance(a, b);
        if d > best_dist {
            best_dist = d;
            best_idx = Some(idx);
        }
    }
    if let Some(split) = best_idx {
        keep[split] = true;
        rdp_mark(pts, start, split, eps, keep);
        rdp_mark(pts, split, end, eps, keep);
    }
}

/// Summarize an ordered world-frame trail into path statistics plus a bounded,
/// corner-preserving ordered route (`<= 32` waypoints) so Mouse can describe
/// or retrace where it has travelled without overflowing tool output limits.
pub(super) fn summarize_trail(
    trail: &[Point],
    headings: &[Option<f64>],
    saved_to_disk: bool,
) -> Value {
    let n = trail.len();
    if n == 0 {
        return json!({
            "points": 0,
            "length_m": 0.0,
            "net_displacement_m": 0.0,
            "max_excursion_m": 0.0,
            "saved_to_disk": saved_to_disk,
            "route": [],
        });
    }
    let heading_at = |i: usize| headings.get(i).copied().flatten();
    let start = trail[0];
    let end = trail[n - 1];
    let mut length_m = 0.0;
    let mut max_excursion_m = 0.0_f64;
    for (i, &p) in trail.iter().enumerate() {
        if i > 0 {
            length_m += trail[i - 1].distance(p);
        }
        max_excursion_m = max_excursion_m.max(start.distance(p));
    }
    let net_displacement_m = start.distance(end);

    // Step 1: drop redundant stationary jitter unless heading changed >= 45 deg,
    // always retaining start and end.
    let mut filtered_idx = Vec::with_capacity(n.min(MAX_ROUTE_WAYPOINTS * 2));
    filtered_idx.push(0usize);
    for i in 1..n.saturating_sub(1) {
        let prev = *filtered_idx.last().unwrap();
        let moved = trail[prev].distance(trail[i]) >= 0.025;
        let turned = match (heading_at(prev), heading_at(i)) {
            (Some(a), Some(b)) => yaw_error(b, a).abs() >= 45.0,
            _ => false,
        };
        if moved || turned {
            filtered_idx.push(i);
        }
    }
    if n > 1 {
        filtered_idx.push(n - 1);
    }

    // Step 2: if still above MAX_ROUTE_WAYPOINTS, run adaptive RDP on XY geometry
    // (falling back to uniform stride if mostly in-place turns).
    let selected_idx: Vec<usize> = if filtered_idx.len() <= MAX_ROUTE_WAYPOINTS {
        filtered_idx
    } else {
        let fpts: Vec<Point> = filtered_idx.iter().map(|&i| trail[i]).collect();
        let mut chosen = None;
        for eps in [0.03, 0.05, 0.08, 0.12, 0.18, 0.25, 0.40] {
            let mut keep = vec![false; fpts.len()];
            keep[0] = true;
            keep[fpts.len() - 1] = true;
            rdp_mark(&fpts, 0, fpts.len() - 1, eps, &mut keep);
            let kept: Vec<usize> = keep
                .iter()
                .enumerate()
                .filter_map(|(k, &on)| on.then_some(filtered_idx[k]))
                .collect();
            if kept.len() <= MAX_ROUTE_WAYPOINTS {
                chosen = Some(kept);
                break;
            }
        }
        match chosen {
            // If mostly in-place rotation (RDP collapses to 2 points) while we have many
            // distinct heading samples, keep evenly spaced samples so turns remain visible.
            Some(kept) if kept.len() >= 3 || net_displacement_m >= 0.08 => kept,
            _ => {
                let mut evenly = Vec::with_capacity(MAX_ROUTE_WAYPOINTS);
                let last = filtered_idx.len() - 1;
                for slot in 0..MAX_ROUTE_WAYPOINTS {
                    let pos =
                        (slot * last + (MAX_ROUTE_WAYPOINTS - 1) / 2) / (MAX_ROUTE_WAYPOINTS - 1);
                    let idx = filtered_idx[pos];
                    if evenly.last().copied() != Some(idx) {
                        evenly.push(idx);
                    }
                }
                if evenly.last().copied() != Some(n - 1) {
                    evenly.push(n - 1);
                }
                evenly
            }
        }
    };

    let route: Vec<Value> = selected_idx
        .iter()
        .map(|&i| trail_pose_json(trail[i], heading_at(i)))
        .collect();
    let mut out = json!({
        "points": n,
        "length_m": round_mm(length_m),
        "net_displacement_m": round_mm(net_displacement_m),
        "max_excursion_m": round_mm(max_excursion_m),
        "saved_to_disk": saved_to_disk,
        "start": trail_pose_json(start, heading_at(0)),
        "end": trail_pose_json(end, heading_at(n - 1)),
        "route": route,
    });
    if selected_idx.len() < n {
        out["decimated_from"] = json!(n);
    }
    out
}

fn compact_space(m: &SpatialMap) -> Value {
    let mut views = Vec::new();
    for v in &m.viewpoints {
        let (f, r) = m.pose.local(v.pose.position);
        let bearing = if f.hypot(r) < 0.05 {
            yaw_error(v.pose.heading_deg, m.pose.heading_deg)
        } else {
            r.atan2(f).to_degrees()
        };
        let mut last = m.pose.position;
        let mut travel = 0.;
        for &p in &v.path {
            travel += last.distance(p);
            last = p;
        }
        let (problem, truncated, check_path): (Option<String>, bool, Vec<Point>) =
            match candidate_route(m, v) {
                Ok(Route::Pivot(_)) => (None, false, v.path.clone()),
                Ok(Route::Path { points, truncated }) => (
                    None,
                    truncated,
                    points.iter().map(|p| p.world(m.pose)).collect(),
                ),
                Err(e) => (Some(e.to_string()), false, v.path.clone()),
            };
        let pin = m.blocking_pin(&check_path, CLEARANCE + KEEP_OUT_MARGIN);
        let mut item = json!({
            "id":v.id,"pose":v.pose,"bearing_deg":bearing.round(),
            "travel_m":(travel*100.).round()/100.,"predicted_new_m2":v.predicted_new_m2,
            "blocked_by":pin.map(|l|&l.label),"route_error":problem,
            "route_available":pin.is_none() && problem.is_none()
        });
        if truncated {
            item["truncated"] = json!(true);
        }
        views.push(item);
    }
    // Keep the text side of each frame bounded even on a fully pinned map.
    // Every pin remains in the raster and participates in route checks.
    let shown = m.landmarks.len().min(24);
    let shown_tracks = m.tracked_low_obstacles.len().min(24);
    let mut out = json!({
        "revision":m.revision,"pose":m.pose,"cell_m":m.cell_m,
        "camera_pan_deg":m.pan_deg,"approx_horizontal_fov_deg":m.camera_fov_deg,
        "viewpoints":views,"landmarks":&m.landmarks[..shown],"more_landmarks":m.landmarks.len()-shown,
        "trail_points":m.trail.len(),
        "trail_summary":summarize_trail(&m.trail, &m.trail_headings_deg, m.trail_saved_to_disk),
        "orientation":"Image up is forward. World +X right, +Y forward at 0 deg. Clockwise positive."
    });
    if !m.tracked_low_obstacles.is_empty() {
        out["tracked_low_obstacles"] = json!(&m.tracked_low_obstacles[..shown_tracks]);
        if m.tracked_low_obstacles.len() > shown_tracks {
            out["more_tracked_low_obstacles"] = json!(m.tracked_low_obstacles.len() - shown_tracks);
        }
    }
    if m.invalid_tracked_low_obstacles > 0 {
        out["invalid_tracked_low_obstacles"] = json!(m.invalid_tracked_low_obstacles);
    }
    if !m.tactile_obstacles.is_empty() {
        let shown_tactile = m.tactile_obstacles.len().min(16);
        out["tactile_obstacles"] = json!(&m.tactile_obstacles[..shown_tactile]);
        if m.tactile_obstacles.len() > shown_tactile {
            out["more_tactile_obstacles"] = json!(m.tactile_obstacles.len() - shown_tactile);
        }
    }
    if m.pose_uncertain {
        out["pose_uncertain"] = json!(true);
        if let Some(reason) = &m.pose_uncertain_reason {
            out["pose_uncertain_reason"] = json!(reason);
        }
    }
    out
}

/// Progressively shorten optional fields so `get_map_image`'s exact engine-charged
/// multimodal message size (canonical escaped text + image metadata overhead) fits safely
/// under the 2-tool 8 KiB quota without ever triggering `context_truncated`.
fn fit_map_result_budget(result: &mut Value, images: &[ImageAttachment], max_bytes: u64) {
    let charged = |v: &Value| {
        playtime_engine::tool_message_with_images_text_bytes("get_map_image", v, images)
    };
    if charged(result) <= max_bytes {
        return;
    }
    // 1. Trim older motion history and episodic logs first.
    for (parent_ptr, list_key, more_key) in [
        ("/body", "recent_steps", "recent_steps_omitted"),
        ("", "experience", "experience_omitted"),
        ("/space", "recent_views", "more_recent_views"),
    ] {
        loop {
            if charged(result) <= max_bytes {
                return;
            }
            let Some(parent) = (if parent_ptr.is_empty() {
                Some(&mut *result)
            } else {
                result.pointer_mut(parent_ptr)
            }) else {
                break;
            };
            let Some(arr) = parent.get_mut(list_key).and_then(Value::as_array_mut) else {
                break;
            };
            if arr.is_empty() {
                break;
            }
            arr.pop();
            let prev = parent.get(more_key).and_then(Value::as_u64).unwrap_or(0);
            parent[more_key] = json!(prev + 1);
        }
    }
    // 2. Trim verbose non-safety body prose/panels before touching spatial obstacles.
    for (ptr, key) in [
        ("/body", "charging_estimate_note"),
        ("/body", "bus_load_note"),
        ("/body/front_depth", "read_hint"),
        ("/body/rear_depth", "read_hint"),
        ("/body/console", "override"),
        ("/body", "host"),
        ("/body", "acoustic"),
        ("/body", "camera_profile"),
        ("/body", "identity"),
        ("/body", "last_step"),
        ("/body", "last_roam"),
        ("/body", "motion_since_last_check"),
        ("/space", "sectors_deg_min_m_masked"),
        ("/space", "trail_summary"),
    ] {
        if charged(result) <= max_bytes {
            return;
        }
        if let Some(obj) = result.pointer_mut(ptr).and_then(Value::as_object_mut) {
            obj.remove(key);
        }
    }
    // 3. Trim console event tails and obstacle/landmark lists while keeping newest/nearest items.
    for (parent_ptr, list_key, more_key) in [
        ("/body/console", "recent_events", "recent_events_omitted"),
        (
            "/space",
            "tracked_low_obstacles",
            "more_tracked_low_obstacles",
        ),
        ("/space", "tactile_obstacles", "more_tactile_obstacles"),
        ("/space", "landmarks", "more_landmarks"),
    ] {
        loop {
            if charged(result) <= max_bytes {
                return;
            }
            let Some(parent) = result.pointer_mut(parent_ptr) else {
                break;
            };
            let Some(arr) = parent.get_mut(list_key).and_then(Value::as_array_mut) else {
                break;
            };
            if arr.is_empty() {
                break;
            }
            arr.pop();
            let prev = parent.get(more_key).and_then(Value::as_u64).unwrap_or(0);
            parent[more_key] = json!(prev + 1);
        }
    }
    if charged(result) <= max_bytes {
        return;
    }
    // 4. Final bounded fallback preserving essential navigation, fusion, lift, and uncertainty state.
    let mut minimal_space = json!({
        "revision": result["space"]["revision"],
        "pose": result["space"]["pose"],
        "viewpoints": result["space"]["viewpoints"],
    });
    if result["space"]["pose_uncertain"] == true {
        minimal_space["pose_uncertain"] = json!(true);
        if let Some(r) = result["space"]
            .get("pose_uncertain_reason")
            .filter(|v| !v.is_null())
        {
            minimal_space["pose_uncertain_reason"] = r.clone();
        }
    }
    let mut minimal_body = json!({
        "tether_state": result["body"]["tether_state"],
        "motion_armed": result["body"]["motion_armed"],
        "motion_mode": result["body"]["motion_mode"],
        "forward_clearance_m": result["body"]["forward_clearance_m"],
        "world": {
            "fusion": result["body"]["world"]["fusion"],
        }
    });
    for key in ["lift_latched", "lift_event_id", "lift_hold_active"] {
        if let Some(v) = result["body"].get(key).filter(|v| !v.is_null()) {
            minimal_body[key] = v.clone();
        }
    }
    *result = json!({
        "ok": true,
        "image_sha256": result["image_sha256"],
        "budget_compacted": true,
        "body": minimal_body,
        "space": minimal_space,
    });
}

pub(super) fn parse_pi_map_values(m_val: Value, v_val: Value) -> Result<SpatialMap> {
    let m: PiMap = serde_json::from_value(m_val)?;
    let v: PiViews = serde_json::from_value(v_val)?;
    pi_map(m, v)
}

impl MouseWorkspace {
    pub(super) fn cached_scene(&self) -> Option<SpatialMap> {
        let cur_ep = self.last_map_epoch_seen.lock().ok().and_then(|g| *g);
        self.last_scene.lock().ok().and_then(|g| {
            let (ep, map) = g.as_ref()?;
            if cur_ep.is_some() && ep.is_some() && *ep != cur_ep {
                None
            } else {
                Some(map.clone())
            }
        })
    }

    pub(super) fn cached_live_pose(&self) -> Option<MapPose> {
        self.last_live_pose.lock().ok().and_then(|g| *g)
    }

    pub(super) async fn get_scene(
        &self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<SpatialMap> {
        if let Some(sim) = &self.sim {
            let map = sim.map();
            if let Ok(mut g) = self.last_scene.lock() {
                *g = Some((None, map.clone()));
            }
            if let Ok(mut pg) = self.last_live_pose.lock() {
                *pg = Some(map.pose);
            }
            return Ok(map);
        }
        for _ in 0..3 {
            let m: PiMap = serde_json::from_value(
                self.live_get_json("/map?cells=1", deadline, cancel.clone())
                    .await?,
            )?;
            let v: PiViews = serde_json::from_value(
                self.live_get_json("/viewpoints", deadline, cancel.clone())
                    .await?,
            )?;
            if m.revision == v.revision {
                let map = pi_map(m, v)?;
                let cur_ep = self.last_map_epoch_seen.lock().ok().and_then(|g| *g);
                if let Ok(mut g) = self.last_scene.lock() {
                    *g = Some((cur_ep, map.clone()));
                }
                if let Ok(mut pg) = self.last_live_pose.lock() {
                    *pg = Some(map.pose);
                }
                return Ok(map);
            }
        }
        Err("map changed during capture, inspect again".into())
    }
    pub(super) async fn map_image(
        &mut self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let mut body = self.fetch_vitals(deadline, cancel.clone()).await?;
        // N2: Detect external server map resets via increasing `world.map_epoch` so
        // pre-reset visual sightlines and poses are excluded from the new map frame.
        if let Some(ep) = body.pointer("/world/map_epoch").and_then(Value::as_u64) {
            if self.last_live_map_epoch.is_some_and(|prev| ep > prev) {
                self.views.advance_map_epoch();
                self.views.save_for_notes(&self.notes_path);
            }
            self.last_live_map_epoch = Some(ep);
        }
        // B2: Avoid duplicating tactile obstacles in both `body.world` and `space`.
        if let Some(world) = body.get_mut("world").and_then(Value::as_object_mut) {
            world.remove("tactile_obstacles");
            world.remove("more_tactile_obstacles");
        }
        let mut map = self.get_scene(deadline, cancel.clone()).await?;
        map.sightings = self.views.map_sightlines(32);
        if self.sim.is_none() {
            // The live map is valid independently of gimbal telemetry. Only draw a
            // lens cone when `moused` explicitly reports an optical FOV (marking it
            // approximate unless `projection_calibrated` is true); never invent one.
            map.pan_deg = body["gimbal_pan_deg"].as_f64();
            if body["projection_calibrated"] == true
                && let Some(fov) = body["horizontal_fov_deg"]
                    .as_f64()
                    .filter(|v| v.is_finite() && (1.0..180.0).contains(v))
            {
                map.camera_fov_deg = Some(fov);
                map.camera_fov_calibrated = true;
                if map.pan_deg.is_none() {
                    map.pan_deg = Some(0.0);
                }
            } else if let Some(fov) = body["camera_profile"]["horizontal_fov_deg"]
                .as_f64()
                .filter(|v| v.is_finite() && (1.0..180.0).contains(v))
            {
                map.camera_fov_deg = Some(fov);
                map.camera_fov_calibrated = false;
                if map.pan_deg.is_none() {
                    map.pan_deg = Some(0.0);
                }
            }
        }
        let mut space = compact_space(&map);
        let recent_views = self.views.list_recent_current_epoch(8);
        if !recent_views.is_empty() {
            space["recent_views"] = Value::Array(recent_views);
        }
        if let Some(sim) = &self.sim {
            // Camera coverage changes while stationary, independently of
            // the map revision. Recheck the actual path again in follow().
            for (idx, view) in map.viewpoints.iter().enumerate() {
                let item = &mut space["viewpoints"][idx];
                let check_path: Vec<Point> = match candidate_route(&map, view) {
                    Ok(Route::Path { points, .. }) => {
                        points.iter().map(|p| p.world(map.pose)).collect()
                    }
                    _ => view.path.clone(),
                };
                if let Some(veto) = sim.visual_check(&check_path) {
                    item["route_available"] = json!(false);
                    item["visual_check"] = veto;
                } else {
                    item["visual_check"] = json!({"ok":true});
                }
            }
            space["scan_age_ms"] = json!(0);
            space["sectors_deg_min_m_masked"] = Value::Array(
                sim.sectors
                    .iter()
                    .enumerate()
                    .map(|(i, minimum)| {
                        let bearing = if i == 0 { 180 } else { i as i32 * 15 - 180 };
                        json!([bearing, minimum, minimum.is_none()])
                    })
                    .collect(),
            );
        } else {
            let sectors = self
                .live_get_json("/lidar/sectors", deadline, cancel.clone())
                .await?;
            space["scan_age_ms"] = sectors["scan_age_ms"].clone();
            space["sectors_deg_min_m_masked"] = Value::Array(
                sectors["sectors"]
                    .as_array()
                    .ok_or("invalid sectors")?
                    .iter()
                    .take(24)
                    .map(|s| json!([s["bearing_deg"], s["min_m"], s["masked"]]))
                    .collect(),
            );
        }
        let rev = map.revision;
        let (map, png) = bounded(deadline, &cancel, async move {
            Ok(tokio::task::spawn_blocking(move || {
                let png = draw::render_png(&map);
                (map, png)
            })
            .await?)
        })
        .await?;
        let png = png?;
        let mut caption = format!("Mouse map rev {rev}, forward up, red pins are keep-outs");
        if !map.tracked_low_obstacles.is_empty() {
            caption.push_str(", amber T-badges are ToF low obstacles");
        }
        if !map.tactile_obstacles.is_empty() {
            caption.push_str(", magenta B-badges are tactile bumps");
        }
        if map.pose_uncertain {
            caption.push_str(" [POSE UNCERTAIN]");
        }
        let img = ImageAttachment::from_bytes(
            "image/png",
            &png,
            Some(draw::WIDTH),
            Some(draw::HEIGHT),
            Some(caption),
        )
        .map_err(|e| e.0)?;
        self.save_tool_image(&img.sha256, "png", &png);
        self.offered = Some(map);
        let mut result = json!({
            "ok": true,
            "image_sha256": img.sha256,
            "body": body,
            "space": space,
            "experience": self.recent,
            "purpose": {"mission": self.mission}
        });
        let images = vec![img];
        fit_map_result_budget(&mut result, &images, 7_800);
        self.publish_scratch_bytes("latest_map.png", &png);
        self.publish_scratch_json("map_state.json", &result);
        Ok(Outcome::ToolWithImages { result, images })
    }
    pub(super) fn remember(&mut self, req: &ToolRequest, outcome: &Outcome) {
        if !matches!(
            req.name.as_str(),
            "step"
                | "move_path"
                | "navigate_to_viewpoint"
                | "goto"
                | "orbit_landmark"
                | "drive_around"
                | "survey_from_here"
                | "stop"
                | "look"
                | "panorama"
                | "locate_object"
                | "record_landmark"
        ) {
            return;
        }
        let res = match outcome {
            Outcome::Tool(v) | Outcome::ToolWithImages { result: v, .. } => v,
            _ => return,
        };
        let result = res
            .get("stop_reason")
            .or_else(|| res.get("reason"))
            .or_else(|| res.get("error"))
            .and_then(Value::as_str)
            .unwrap_or(if res["ok"] == true { "ok" } else { "failed" });
        let mut item =
            json!({"tool":req.name,"outcome":result.chars().take(150).collect::<String>()});
        for k in [
            "ok",
            "settled",
            "step_id",
            "roam_id",
            "mode",
            "move",
            "travel_cm",
            "distance_m",
            "elapsed_s",
            "gyro_deg",
            "pose",
            "camera_mount",
            "pan_deg",
            "tilt_deg",
            "blocked_by",
            "replanned",
            "partial_segment",
            "destination_reached",
            "nudge_ticks",
            "path_splices",
            "dry_run",
            "stops_completed",
            "stops_requested",
            "completed_full_circle",
            "net_drift_m",
            "view_id",
            "linked_view_id",
        ] {
            if let Some(v) = res.get(k) {
                item[k] = v.clone();
            }
        }
        for k in [
            "id",
            "frame_id",
            "name",
            "landmark",
            "kind",
            "angle_deg",
            "distance_m",
            "radius_m",
        ] {
            if let Some(v) = req
                .arguments
                .get(k)
                .filter(|v| v.is_number() || v.as_str().is_some_and(|s| s.len() <= 80))
            {
                item[k] = v.clone();
            }
        }
        if self.recent.len() >= 8 {
            self.recent.pop_front();
        }
        self.recent.push_back(item);
        self.save_experience();
    }
    pub(super) fn motion_veto(&self, v: &Value) -> Option<Value> {
        if self.motion_dispatched {
            return Some(veto("previous_motion_unconfirmed"));
        }
        if !self.allow_motion {
            return Some(veto("motion_disabled"));
        }
        if v["tether_state"] != "disconnected"
            || matches!(v["charging_estimate"].as_str(), Some("charging" | "full"))
        {
            return Some(
                json!({"ok":false,"vetoed":true,"reason":"tether_not_disconnected",
                "tether_state":v["tether_state"],"charging_estimate":v["charging_estimate"]}),
            );
        }
        if v["lift_latched"] == true || v["console"]["lift_latched"] == true {
            let mut resp = json!({
                "ok": false,
                "vetoed": true,
                "reason": "lift_latched",
                "note": "Motors locked after mid-motion lift. Set Mouse flat on the floor and have the operator tap STOP on the touchscreen or click Acknowledge Lift in Desktop.",
            });
            let lift_id = v
                .get("lift_event_id")
                .filter(|x| !x.is_null())
                .or_else(|| v.pointer("/console/lift_event_id").filter(|x| !x.is_null()));
            if let Some(id) = lift_id {
                resp["lift_event_id"] = id.clone();
            }
            return Some(resp);
        }
        if v["lift_hold_active"] == true || v["console"]["lift_hold_active"] == true {
            return Some(json!({
                "ok": false,
                "vetoed": true,
                "reason": "lift_hold_active",
                "note": "Mouse was lifted while idle. Wait ~2 s flat and stationary on the floor for the lift hold to clear.",
            }));
        }
        if v["motion_armed"] != true {
            return Some(veto("motion_disabled"));
        }
        if v["motion_mode"] != "idle" || v["roam_active"] == true {
            return Some(veto("motion_busy"));
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_motion(
        &mut self,
        endpoint: &str,
        payload: Value,
        allow_replan: bool,
        start_pose: Option<MapPose>,
        is_partial_leg: bool,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        // One request, no retry on ambiguous response. Track the accepted Pi step ID
        // through at most one bounded Pi-side `replaced_by_step_id` replan handoff when
        // explicitly eligible (opted-in `/goto` after a settled `obstacle_veto`).
        let resp = match self
            .live_post_motion(endpoint, &payload, false, deadline, cancel.clone())
            .await?
        {
            LivePostOutcome::Rejected(v) => return Ok(v),
            LivePostOutcome::Accepted { body, .. } => body,
        };
        let initial_id = resp["step_id"].as_u64().ok_or("missing accepted step id")?;
        let plan = resp.get("plan").filter(|v| !v.is_null()).cloned();
        let initial_route_sig = accepted_route_signature(&resp, plan.as_ref(), initial_id);
        let oled_route = if self.oled_supported {
            extract_oled_route_points(endpoint, &payload, plan.as_ref())
        } else {
            None
        };
        let console_scene = if self.console_canvas_ready() {
            self.cached_scene()
        } else {
            None
        };
        let display_pose = start_pose.or_else(|| self.cached_live_pose());
        let console_route = if self.console_canvas_ready() {
            extract_world_route_points(endpoint, &payload, plan.as_ref(), display_pose)
        } else {
            None
        };
        let oled_mode_label = match endpoint {
            "/goto" => "GOTO",
            "/orbit" => "ORBIT",
            "/path" => "PATH",
            _ => "MOVE",
        };
        let mut last_oled_push: Option<Instant> = None;
        let mut last_console_push: Option<Instant> = None;
        if let Some((ref pts, total_len)) = oled_route {
            let segs = pts.len().saturating_sub(1).max(1);
            let fb = super::oled_viz::render_route_progress_oled(
                pts,
                0,
                0.0,
                oled_mode_label,
                &format!("SEG 1/{segs}"),
                (total_len > 0.0).then_some(total_len),
            );
            self.push_oled_bitmap(&fb, deadline, cancel.clone()).await;
            last_oled_push = Some(Instant::now());
        }
        if let Some((ref pts, total_len)) = console_route {
            let segs = pts.len().saturating_sub(1).max(1);
            let sub = if total_len > 0.0 {
                format!("{total_len:.2}M REMAINING")
            } else {
                "NAVIGATING...".to_owned()
            };
            let frame = super::console_viz::render_nav_map_console(
                console_scene.as_ref(),
                display_pose,
                pts,
                0,
                0.0,
                true,
                &format!("{oled_mode_label} SEG 1/{segs}"),
                &sub,
            );
            self.queue_console_canvas_activity(&frame, true, 30.0);
            last_console_push = Some(Instant::now());
        }
        let mut id = initial_id;
        let mut replanned = false;
        let mut poll_transport_errors = 0u8;
        loop {
            bounded(deadline, &cancel, async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(())
            })
            .await?;
            let status = match self
                .live_get_json("/motion", deadline, cancel.clone())
                .await
            {
                Ok(status) => {
                    poll_transport_errors = 0;
                    status
                }
                Err(err)
                    if poll_transport_errors < 2
                        && !cancel.is_cancelled()
                        && deadline.saturating_duration_since(Instant::now())
                            > Duration::from_millis(400)
                        && err.downcast_ref::<reqwest::Error>().is_some() =>
                {
                    poll_transport_errors += 1;
                    continue;
                }
                Err(err) => return Err(err),
            };
            if let Some((ref pts, total_len)) = oled_route
                && last_oled_push.is_none_or(|t| t.elapsed() >= Duration::from_millis(400))
                && consistent_active_step_id(&status) == Some(id)
            {
                let total_segs = pts.len().saturating_sub(1).max(1);
                let active_seg = status["path_active_segment"]
                    .as_u64()
                    .map(|s| (s as usize).min(total_segs.saturating_sub(1)))
                    .unwrap_or(0);
                let rem_m = status["path_remaining_m"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0);
                let frac = estimate_segment_fraction(pts, active_seg, rem_m, total_len);
                let fb = super::oled_viz::render_route_progress_oled(
                    pts,
                    active_seg,
                    frac,
                    oled_mode_label,
                    &format!("SEG {}/{total_segs}", active_seg + 1),
                    rem_m,
                );
                self.push_oled_bitmap(&fb, deadline, cancel.clone()).await;
                last_oled_push = Some(Instant::now());
            }
            if let Some((ref pts, total_len)) = console_route
                && !replanned
                && last_console_push.is_none_or(|t| t.elapsed() >= Duration::from_millis(900))
                && consistent_active_step_id(&status) == Some(id)
            {
                let total_segs = pts.len().saturating_sub(1).max(1);
                let active_seg = status["path_active_segment"]
                    .as_u64()
                    .map(|s| (s as usize).min(total_segs.saturating_sub(1)))
                    .unwrap_or(0);
                let rem_m = status["path_remaining_m"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0);
                let frac = estimate_segment_fraction(pts, active_seg, rem_m, total_len);
                let sub = match rem_m {
                    Some(m) => format!("{m:.2}M REMAINING"),
                    None => "NAVIGATING...".to_owned(),
                };
                let frame = super::console_viz::render_nav_map_console(
                    console_scene.as_ref(),
                    display_pose,
                    pts,
                    active_seg,
                    frac,
                    true,
                    &format!("{oled_mode_label} SEG {}/{total_segs}", active_seg + 1),
                    &sub,
                );
                self.queue_console_canvas_activity(&frame, true, 30.0);
                last_console_push = Some(Instant::now());
            }
            let done = &status["last_step"];
            if done["step_id"] == id {
                if let Some(raw_next) = done.get("replaced_by_step_id").filter(|v| !v.is_null()) {
                    let valid_handoff = allow_replan
                        && !replanned
                        && done["stop_reason"] == "obstacle_veto"
                        && done["settled_at_rest"] == true
                        && raw_next.as_u64().is_some_and(|n| {
                            n != id && consistent_active_step_id(&status) == Some(n)
                        });
                    if valid_handoff {
                        id = raw_next.as_u64().unwrap();
                        replanned = true;
                        continue;
                    }
                    // Contradictory, unauthorized, chained, or malformed replan handoff.
                    // Release cleanup responsibility ONLY when the supervisor is consistently idle,
                    // in independent manual `/drive`, or running an identifiable unrelated step.
                    let unrelated_driver = is_consistent_idle(&status)
                        || is_consistent_manual_drive(&status)
                        || raw_next.as_u64().is_some_and(|next_id| {
                            consistent_active_step_id(&status)
                                .is_some_and(|act| act != id && act != initial_id && act != next_id)
                        });
                    self.motion_dispatched = !unrelated_driver;
                    return Err(
                        "inconsistent or unauthorized replan handoff from supervisor; inspect motion state before continuing"
                            .into(),
                    );
                }
                // Reject contradictory snapshots where the tracked step is reported BOTH completed
                // and still active (or mode/active_step_id disagree with supervisor invariants).
                let consistent_terminal = is_consistent_idle(&status)
                    || is_consistent_manual_drive(&status)
                    || consistent_active_step_id(&status)
                        .is_some_and(|act| act != id && act != initial_id);
                if !consistent_terminal {
                    self.motion_dispatched = true;
                    return Err(
                        "contradictory motion snapshot: tracked step reported both active and completed"
                            .into(),
                    );
                }
                self.motion_dispatched = false;
                let success =
                    done["stop_reason"] == "target_reached" && done["settled_at_rest"] == true;
                let splices_opt = match done.get("path_splices") {
                    None | Some(Value::Null) => Some(0u64),
                    Some(v) => v.as_u64(),
                };
                let done_route_sig = done["move_spec"].as_str().and_then(canonical_move_spec);
                let route_unchanged_confirmed = !replanned
                    && splices_opt == Some(0)
                    && initial_route_sig.is_some()
                    && done_route_sig.is_some()
                    && initial_route_sig == done_route_sig;
                let mut result = json!({"ok":success,"step_id":id,"move":done["move_spec"],
                    "stop_reason":done["stop_reason"],"settled":done["settled_at_rest"],"gyro_deg":done["gyro_deg"],
                    "travel_cm":done["travel_cm"],"duration_ms":done["duration_ms"]});
                if let Some(clr) = status["lidar"]["forward_clearance_m"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v > 0.0)
                {
                    result["forward_clearance_m"] = json!(round_mm(clr));
                }
                if let Some(reflex_veto) = status["lidar"]["reflex_veto"].as_bool() {
                    result["reflex_veto"] = json!(reflex_veto);
                }
                if replanned {
                    result["replanned"] = json!(true);
                    result["initial_step_id"] = json!(initial_id);
                }
                if let Some(n) = done["nudge_ticks"].as_u64().filter(|&n| n > 0) {
                    result["nudge_ticks"] = json!(n);
                }
                if let Some(s) = splices_opt.filter(|&s| s > 0) {
                    result["path_splices"] = json!(s);
                }
                let plan_truncated = plan
                    .as_ref()
                    .and_then(|p| p.get("truncated").and_then(Value::as_bool));
                if let Some(p) = plan {
                    match plan_truncated {
                        Some(true) => {
                            result["partial_segment"] = json!(true);
                            result["destination_reached"] = json!(false);
                        }
                        Some(false) if success && route_unchanged_confirmed => {
                            result["destination_reached"] = json!(true);
                        }
                        _ => {
                            result["destination_reached"] = json!(false);
                        }
                    }
                    let keep_plan_key = route_unchanged_confirmed
                        || (plan_truncated == Some(true)
                            && !replanned
                            && splices_opt == Some(0)
                            && (initial_route_sig.is_none()
                                || done_route_sig.is_none()
                                || initial_route_sig == done_route_sig));
                    if keep_plan_key {
                        result["plan"] = p;
                    } else {
                        result["initial_plan"] = p;
                    }
                } else if replanned {
                    result["destination_reached"] = json!(false);
                }

                // B4: Emit terminal console frame strictly from the validated navigation outcome,
                // never claiming ARRIVED / 0.00M on truncated, replanned, or unsuccessful moves.
                if let Some((ref pts, _)) = console_route {
                    let partial = is_partial_leg || plan_truncated == Some(true);
                    let route_diverged = replanned || splices_opt != Some(0);
                    let dest_reached = if result.get("destination_reached").is_some() {
                        result["destination_reached"] == true && !partial
                    } else {
                        success && route_unchanged_confirmed && !partial
                    };
                    let total_segs = pts.len().saturating_sub(1).max(1);
                    let (route_slice, seg, frac, show_marker, title, sub): (
                        &[(f64, f64)],
                        usize,
                        f64,
                        bool,
                        String,
                        String,
                    ) = if dest_reached {
                        (
                            pts.as_slice(),
                            total_segs.saturating_sub(1),
                            1.0,
                            true,
                            format!("{oled_mode_label} ARRIVED"),
                            "0.00M REMAINING".to_owned(),
                        )
                    } else if success && partial && !route_diverged {
                        (
                            pts.as_slice(),
                            total_segs.saturating_sub(1),
                            1.0,
                            true,
                            format!("{oled_mode_label} LEG DONE"),
                            "PARTIAL ROUTE".to_owned(),
                        )
                    } else if success {
                        (
                            &[],
                            0,
                            0.0,
                            false,
                            format!(
                                "{oled_mode_label} {}",
                                if replanned { "REPLANNED" } else { "STEP DONE" }
                            ),
                            "REFRESH MAP".to_owned(),
                        )
                    } else {
                        let reason_clean = done["stop_reason"]
                            .as_str()
                            .unwrap_or("stopped")
                            .replace('_', " ")
                            .to_ascii_uppercase();
                        (
                            if route_diverged { &[] } else { pts.as_slice() },
                            0,
                            0.0,
                            false,
                            format!("{oled_mode_label} STOPPED"),
                            reason_clean,
                        )
                    };
                    let frame = super::console_viz::render_nav_map_console(
                        console_scene.as_ref(),
                        display_pose,
                        route_slice,
                        seg,
                        frac,
                        show_marker,
                        &title,
                        &sub,
                    );
                    self.queue_console_canvas_activity(&frame, true, 20.0);
                }
                return Ok(result);
            }
            if consistent_active_step_id(&status) != Some(id) {
                // Release cleanup responsibility ONLY when we see a consistent idle supervisor,
                // independent manual `/drive`, or another identified step. Malformed or ambiguous
                // snapshots retain cleanup responsibility.
                let unrelated_or_idle = is_consistent_idle(&status)
                    || is_consistent_manual_drive(&status)
                    || consistent_active_step_id(&status)
                        .is_some_and(|act| act != id && act != initial_id);
                self.motion_dispatched = !unrelated_or_idle;
                return Err(
                    "step completion unconfirmed, inspect motion state before continuing".into(),
                );
            }
        }
    }

    async fn dispatch_live_dry_run(
        &mut self,
        endpoint: &str,
        payload: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let (status, resp) = match self
            .live_post_motion(endpoint, payload, true, deadline, cancel)
            .await?
        {
            LivePostOutcome::Rejected(v) => return Ok(v),
            LivePostOutcome::Accepted { status, body } => (status, body),
        };
        if status == 202 || resp.get("step_id").is_some_and(|v| !v.is_null()) {
            // Positive evidence that a preview unexpectedly accepted live motion. Mark dispatched
            // so execute_tool and session cleanup immediately issue bounded emergency `/stop`.
            self.motion_dispatched = true;
            return Err(format!(
                "supervisor accepted unexpected live step on {endpoint} dry_run; stopping motion"
            )
            .into());
        }
        if status != 200 || resp["ok"] != true || resp["dry_run"] != true {
            return Err(format!(
                "supervisor returned invalid dry_run preview response for {endpoint}"
            )
            .into());
        }
        Ok(resp)
    }

    /// Project from the latest observation and retain measured footprints
    /// as camera evidence. This neither writes pins nor arms motion. The
    /// simulator's object list, scan and current gimbal pose are never queried.
    pub(super) fn locate_object(&mut self, args: &Value) -> Value {
        let Some(sim) = &mut self.sim else {
            return json!({"ok":false,"reason":"uncalibrated_camera"});
        };
        let mut project = || -> std::result::Result<Value, &'static str> {
            let id = args["frame_id"].as_u64().ok_or("missing_frame_id")?;
            let exposure = sim
                .frames
                .iter()
                .find(|f| f.id == id)
                .ok_or("stale_or_unknown_frame")?;
            let frame = exposure.frame;
            let pixel = |key: &str| args[key].as_f64().ok_or("incomplete_pixel");
            let a = [pixel("x_px")?, pixel("y_px")?];
            let raw_a = frame.floor_hit(a[0], a[1])?;
            if args.get("x2_px").is_none() && args.get("y2_px").is_none() {
                return Ok(json!({"ok":true,"source":"simulated","frame_id":id,
                    "assumption":"level floor","contact":raw_a}));
            }
            let b = [pixel("x2_px")?, pixel("y2_px")?];
            let raw_b = frame.floor_hit(b[0], b[1])?;
            let raw = frame.square(&raw_a, &raw_b)?;
            let image =
                tiny_skia::Pixmap::decode_png(&exposure.png).map_err(|_| "invalid_frame")?;
            let [u, v] = contact::refine_edge(&image, a, b).ok_or("unconfirmed_edge")?;
            let first = frame.floor_hit(u[0], u[1])?;
            let second = frame.floor_hit(v[0], v[1])?;
            let square = frame.square(&first, &second)?;
            sim.inspection.remember_square(&square);
            Ok(json!({"ok":true,"source":"simulated","frame_id":id,
                "assumption":"complete bottom edge of a square on a level floor",
                "refined_pixels":[u,v],"unrefined_center":raw.center,
                "contact":first,"contact2":second,"side_m":square.side_m,
                "suggested_pin":{"x_m":square.center.x_m,"y_m":square.center.y_m,
                    "radius_m":square.radius_m,"low_obstacle":true}}))
        };
        project().unwrap_or_else(|reason| json!({"ok":false,"reason":reason}))
    }

    pub(super) async fn record_landmark(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let name = args["name"].as_str().ok_or("name required")?.trim();
        let low = args["low_obstacle"]
            .as_bool()
            .ok_or("specify low_obstacle explicitly")?;
        let radius = args["radius_m"]
            .as_f64()
            .ok_or("provide a footprint radius in metres")?;
        if !(0.04..=0.50).contains(&radius) {
            return Err("radius_m outside 0.04..0.50".into());
        }
        let map = self.get_scene(deadline, cancel.clone()).await?;
        let has_local = !args["dx_m"].is_null() || !args["dy_m"].is_null();
        let has_world = !args["x_m"].is_null() || !args["y_m"].is_null();
        let has_bearing = !args["bearing_deg"].is_null();
        let has_world_heading = !args["world_heading_deg"].is_null();
        let has_range = !args["range_m"].is_null();
        let mode_count = usize::from(has_local)
            + usize::from(has_world)
            + usize::from(has_bearing)
            + usize::from(has_world_heading);
        if mode_count == 0 {
            if has_range {
                return Err(
                    "range_m requires either bearing_deg (body-relative) or world_heading_deg (map-frame)"
                        .into(),
                );
            }
            return Err(
                "missing landmark position: pass (x_m, y_m), (dx_m, dy_m), (bearing_deg, range_m), or (world_heading_deg, range_m)"
                    .into(),
            );
        }
        if mode_count > 1 || ((has_local || has_world) && has_range) {
            return Err("choose exactly one coordinate pair".into());
        }
        let pos = if has_local {
            let dx = args["dx_m"].as_f64().ok_or("missing first coordinate")?;
            let dy = args["dy_m"].as_f64().ok_or("missing second coordinate")?;
            map.pose.world(dx, dy)
        } else if has_world {
            let x = args["x_m"].as_f64().ok_or("missing first coordinate")?;
            let y = args["y_m"].as_f64().ok_or("missing second coordinate")?;
            Point::new(x, y)
        } else if has_bearing {
            let bearing = args["bearing_deg"]
                .as_f64()
                .ok_or("missing first coordinate")?;
            let range = args["range_m"]
                .as_f64()
                .ok_or("missing second coordinate")?;
            if !(0.05..=8.).contains(&range) || !bearing.is_finite() || bearing.abs() > 180. {
                return Err("invalid bearing or distance".into());
            }
            map.pose.world(
                range * bearing.to_radians().cos(),
                range * bearing.to_radians().sin(),
            )
        } else {
            let heading = args["world_heading_deg"]
                .as_f64()
                .ok_or("missing first coordinate")?;
            let range = args["range_m"]
                .as_f64()
                .ok_or("missing second coordinate")?;
            if !(0.05..=8.).contains(&range) || !heading.is_finite() || heading.abs() > 360. {
                return Err("invalid world_heading_deg or distance".into());
            }
            let (s, c) = heading.to_radians().sin_cos();
            Point::new(
                map.pose.position.x_m + range * s,
                map.pose.position.y_m + range * c,
            )
        };
        let pin = Landmark {
            label: name.to_owned(),
            position: pos,
            radius_m: radius,
            keep_out: low,
            visual_only: true,
        };
        pin.validate()?;
        if map.cell(pos).is_none() {
            return Err("landmark outside the known map bounds".into());
        }
        let existing = map
            .landmarks
            .iter()
            .find(|p| p.label.eq_ignore_ascii_case(name));
        if existing.is_none() && map.landmarks.len() >= 128 {
            return Err("landmark store full".into());
        }
        if let Some(old) = existing
            && old.keep_out
            && (!low || radius < old.radius_m || old.position.distance(pos) > 0.01)
        {
            return Err("cannot erase or move a keep-out by reusing its name".into());
        }
        let kind = match args.get("kind").and_then(Value::as_str).map(str::trim) {
            Some(k) if !k.is_empty() && k.len() <= 32 && !k.chars().any(char::is_control) => {
                k.to_owned()
            }
            Some(_) => return Err("kind must be 1..=32 non-control characters".into()),
            None => {
                if low {
                    "low_obstacle".to_owned()
                } else {
                    "visual".to_owned()
                }
            }
        };
        let view_id_arg = match args.get("view_id") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 32)
                    .ok_or("view_id must be a non-empty string (<= 32 chars)")?;
                Some(s.to_owned())
            }
        };
        let note_str = args["note"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(240)
            .collect::<String>();
        let payload = json!({"name":name,"x_m":pos.x_m,"y_m":pos.y_m,"radius_m":radius,"low_obstacle":low,
            "kind":kind,
            "note":note_str});
        let mut result = if let Some(sim) = &mut self.sim {
            if let Some(p) = sim
                .pins
                .iter_mut()
                .find(|p| p.label.eq_ignore_ascii_case(name))
            {
                *p = pin
            } else {
                sim.pins.push(pin);
            }
            sim.revision += 1;
            json!({"ok":true,"landmark":payload})
        } else {
            self.live_post_json("/landmarks", Some(&payload), deadline, cancel)
                .await?
        };
        if let Some(vid) = view_id_arg {
            let linked = self.views.link_landmark(
                &vid,
                name,
                (!note_str.is_empty()).then_some(note_str.as_str()),
            );
            if let Some(linked_id) = linked {
                self.views.save_for_notes(&self.notes_path);
                result["linked_view_id"] = json!(linked_id);
            } else {
                result["linked_view_id"] = Value::Null;
            }
        }
        let (local_f, local_r) = map.pose.local(pos);
        let resolved_range_m = local_f.hypot(local_r);
        let resolved_bearing_deg = if resolved_range_m > 1e-6 {
            local_r.atan2(local_f).to_degrees()
        } else {
            0.0
        };
        let resolved_world_heading_deg =
            (map.pose.heading_deg + resolved_bearing_deg).rem_euclid(360.0);
        result["resolved_from_pose"] = json!({
            "bearing_deg": round_tenth(resolved_bearing_deg),
            "world_heading_deg": round_tenth(resolved_world_heading_deg),
            "range_m": round_mm(resolved_range_m),
        });
        self.offered = None;
        Ok(result)
    }

    pub(super) async fn path_tool(
        &mut self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if !self.allow_motion {
            return Ok(veto("motion_disabled"));
        }
        let args = &request.arguments;
        let nav = request.name == "navigate_to_viewpoint";
        let path = if nav {
            None
        } else {
            let p: Vec<Waypoint> = serde_json::from_value(args["waypoints"].clone())?;
            validate_path(&p)?;
            Some(p)
        };
        let map = self.get_scene(deadline, cancel.clone()).await?;
        let mut nav_truncated = false;
        let path = if let Some(path) = path {
            path
        } else {
            let Some(last) = &self.offered else {
                return Ok(veto("get_map_image_first"));
            };
            if args["revision"].as_u64() != Some(last.revision)
                || map.revision < last.revision
                || last.pose.position.distance(map.pose.position) > 0.04
                || yaw_error(last.pose.heading_deg, map.pose.heading_deg).abs() > 4.
            {
                return Ok(veto("stale_viewpoint"));
            }
            let id = args["id"].as_str().ok_or("missing viewpoint id")?;
            let Some(old) = last.viewpoints.iter().find(|v| v.id == id) else {
                return Ok(veto("unknown_viewpoint"));
            };
            // Stationary LiDAR fusion advances the revision every second. Revalidate the
            // same physical target and use its fresh route, never a recycled letter alone.
            let Some(v) = map.viewpoints.iter().find(|v| {
                v.id == id
                    && v.pose.position.distance(old.pose.position) <= 0.04
                    && yaw_error(v.pose.heading_deg, old.pose.heading_deg).abs() <= 5.
            }) else {
                return Ok(veto("stale_viewpoint"));
            };
            match candidate_route(&map, v) {
                Err(error) => return Ok(veto(&error.to_string())),
                Ok(Route::Pivot(angle)) => {
                    if let Some(pin) = map.blocking_pin(&[map.pose.position], CLEARANCE) {
                        return Ok(
                            json!({"ok":false,"vetoed":true,"reason":"obstacle_veto","blocked_by":pin.label}),
                        );
                    }
                    return self
                        .tool_step(&json!({"kind":"pivot","angle_deg":angle}), deadline, cancel)
                        .await;
                }
                Ok(Route::Path { points, truncated }) => {
                    nav_truncated = truncated;
                    points
                }
            }
        };
        let world: Vec<_> = path.iter().map(|p| p.world(map.pose)).collect();
        if let Some(l) = map.blocking_pin(&world, CLEARANCE + KEEP_OUT_MARGIN) {
            return Ok(
                json!({"ok":false,"vetoed":true,"reason":"obstacle_veto","blocked_by":l.label}),
            );
        }
        let body = self.fetch_vitals(deadline, cancel.clone()).await?;
        if let Some(veto) = self.motion_veto(&body) {
            return Ok(veto);
        }
        self.offered = None;
        let mut res = if let Some(sim) = &mut self.sim {
            sim.follow(&world)
        } else {
            self.dispatch_motion(
                "/path",
                json!({"waypoints":path}),
                false,
                Some(map.pose),
                nav_truncated,
                deadline,
                cancel,
            )
            .await?
        };
        if nav_truncated {
            res["truncated"] = json!(true);
            res["partial_segment"] = json!(true);
            res["destination_reached"] = json!(false);
        }
        Ok(res)
    }

    pub(super) async fn goto_tool(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let dry_run = parse_opt_bool(args, "dry_run", false)?;
        let replan_on_veto = parse_opt_bool(args, "replan_on_veto", true)?;
        let standoff_m = match args.get("standoff_m") {
            None => None,
            Some(v) => {
                let s = v.as_f64().ok_or("standoff_m must be a finite number")?;
                if !s.is_finite() || !(0.0..=1.2).contains(&s) {
                    return Err("standoff_m must be in [0, 1.2]".into());
                }
                Some(s)
            }
        };
        let max_legs = match args.get("max_legs") {
            None => 4usize,
            Some(v) => {
                let n = v.as_u64().ok_or("max_legs must be an integer in 1..=6")?;
                if !(1..=6).contains(&n) {
                    return Err("max_legs must be in 1..=6".into());
                }
                n as usize
            }
        };

        let has_world = !args["x_m"].is_null() || !args["y_m"].is_null();
        let has_local = !args["dx_m"].is_null() || !args["dy_m"].is_null();
        let has_landmark = !args["landmark"].is_null();
        let has_target = !args["target"].is_null();
        let target_kinds = usize::from(has_world)
            + usize::from(has_local)
            + usize::from(has_landmark)
            + usize::from(has_target);
        if target_kinds != 1 {
            return Err(
                "provide exactly one target: (x_m, y_m), (dx_m, dy_m), landmark, or target=\"start\""
                    .into(),
            );
        }
        let follow_trail = parse_opt_bool(args, "follow_trail", has_target)?;

        let mut payload = json!({
            "dry_run": dry_run,
            "replan_on_veto": replan_on_veto,
        });
        if let Some(s) = standoff_m {
            payload["standoff_m"] = json!(s);
        }

        enum GotoTarget {
            World(Point),
            Local(f64, f64),
            Landmark(String),
            Start,
        }
        let target = if has_target {
            let t = args["target"].as_str().ok_or("target must be \"start\"")?;
            if t != "start" {
                return Err("target must be \"start\"".into());
            }
            GotoTarget::Start
        } else if has_world {
            let x = args["x_m"].as_f64().ok_or("x_m must be finite")?;
            let y = args["y_m"].as_f64().ok_or("y_m must be finite")?;
            if !x.is_finite() || !y.is_finite() {
                return Err("x_m and y_m must be finite".into());
            }
            payload["x_m"] = json!(x);
            payload["y_m"] = json!(y);
            GotoTarget::World(Point::new(x, y))
        } else if has_local {
            let dx = args["dx_m"].as_f64().ok_or("dx_m must be finite")?;
            let dy = args["dy_m"].as_f64().ok_or("dy_m must be finite")?;
            if !dx.is_finite() || !dy.is_finite() {
                return Err("dx_m and dy_m must be finite".into());
            }
            payload["dx_m"] = json!(dx);
            payload["dy_m"] = json!(dy);
            GotoTarget::Local(dx, dy)
        } else {
            let name = args["landmark"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 80)
                .ok_or("landmark must be a non-empty string (<= 80 chars)")?
                .to_owned();
            payload["landmark"] = json!(name);
            GotoTarget::Landmark(name)
        };

        if follow_trail || matches!(target, GotoTarget::Start) {
            let explicit_goal = match &target {
                GotoTarget::Start => None,
                GotoTarget::World(pt) => Some((*pt, standoff_m.unwrap_or(0.0))),
                GotoTarget::Local(dx, dy) => {
                    let scene = self.get_scene(deadline, cancel.clone()).await?;
                    Some((scene.pose.world(*dx, *dy), standoff_m.unwrap_or(0.0)))
                }
                GotoTarget::Landmark(name) => {
                    let scene = self.get_scene(deadline, cancel.clone()).await?;
                    let Some(pin) = scene
                        .landmarks
                        .iter()
                        .find(|p| p.label.eq_ignore_ascii_case(name))
                    else {
                        return Ok(
                            json!({"ok":false,"vetoed":true,"reason":"unknown_landmark","landmark":name}),
                        );
                    };
                    let default_standoff = pin.radius_m + CLEARANCE + KEEP_OUT_MARGIN + 0.03;
                    Some((pin.position, standoff_m.unwrap_or(default_standoff)))
                }
            };
            if follow_trail {
                return self
                    .retrace_trail_goto(
                        explicit_goal,
                        standoff_m.unwrap_or(0.0),
                        max_legs,
                        dry_run,
                        deadline,
                        cancel,
                    )
                    .await;
            }
            // target == "start" with explicit follow_trail == false -> direct goto to trail[0].
            let scene = self.get_scene(deadline, cancel.clone()).await?;
            let Some(&origin) = scene.trail.first() else {
                return Ok(veto("no_trail_available"));
            };
            payload["x_m"] = json!(origin.x_m);
            payload["y_m"] = json!(origin.y_m);
            let mut next_args = args.clone();
            if let Some(obj) = next_args.as_object_mut() {
                obj.remove("target");
                obj.insert("x_m".into(), json!(origin.x_m));
                obj.insert("y_m".into(), json!(origin.y_m));
            }
            return Box::pin(self.goto_tool(&next_args, deadline, cancel)).await;
        }

        if !dry_run {
            if !self.allow_motion {
                return Ok(veto("motion_disabled"));
            }
            let body = self.fetch_vitals(deadline, cancel.clone()).await?;
            if let Some(v) = self.motion_veto(&body) {
                return Ok(v);
            }
        }

        if let Some(sim) = &mut self.sim {
            let (raw_goal, eff_standoff) = match target {
                GotoTarget::World(pt) => (pt, standoff_m.unwrap_or(0.0)),
                GotoTarget::Local(dx, dy) => (sim.pose.world(dx, dy), standoff_m.unwrap_or(0.0)),
                GotoTarget::Landmark(name) => {
                    let Some(pin) = sim
                        .pins
                        .iter()
                        .find(|p| p.label.eq_ignore_ascii_case(&name))
                    else {
                        return Ok(
                            json!({"ok":false,"vetoed":true,"reason":"unknown_landmark","landmark":name}),
                        );
                    };
                    let default_standoff = pin.radius_m + CLEARANCE + KEEP_OUT_MARGIN + 0.03;
                    (pin.position, standoff_m.unwrap_or(default_standoff))
                }
                GotoTarget::Start => unreachable!("handled above"),
            };
            let goal = if eff_standoff > 0.02 {
                let d = sim.pose.position.distance(raw_goal);
                if d <= eff_standoff + 0.03 {
                    return Ok(
                        json!({"ok":false,"vetoed":true,"reason":"already_within_standoff"}),
                    );
                }
                let scale = (d - eff_standoff) / d;
                Point::new(
                    sim.pose.position.x_m + (raw_goal.x_m - sim.pose.position.x_m) * scale,
                    sim.pose.position.y_m + (raw_goal.y_m - sim.pose.position.y_m) * scale,
                )
            } else {
                raw_goal
            };
            let Some(world_pts) = sim.plan(goal) else {
                return Ok(json!({"ok":false,"vetoed":true,"reason":"unreachable"}));
            };
            if dry_run {
                let visual = sim
                    .visual_check(&world_pts)
                    .unwrap_or_else(|| json!({"ok": true}));
                let local: Vec<_> = world_pts
                    .iter()
                    .map(|&p| {
                        let (dx_m, dy_m) = sim.pose.local(p);
                        json!({"dx_m": (dx_m * 1000.).round() / 1000., "dy_m": (dy_m * 1000.).round() / 1000.})
                    })
                    .collect();
                let mut total_m = 0.0;
                let mut prev = sim.pose.position;
                for &p in &world_pts {
                    total_m += prev.distance(p);
                    prev = p;
                }
                return Ok(json!({
                    "ok": true,
                    "dry_run": true,
                    "source": "simulated",
                    "plan": {
                        "goal_world": [goal.x_m, goal.y_m],
                        "local_waypoints": local,
                        "total_length_m": (total_m * 1000.).round() / 1000.,
                    },
                    "visual_check": visual,
                }));
            }
            self.offered = None;
            return Ok(sim.follow(&world_pts));
        }

        if dry_run {
            return self
                .dispatch_live_dry_run("/goto", &payload, deadline, cancel)
                .await;
        }
        self.offered = None;
        self.dispatch_motion(
            "/goto",
            payload,
            replan_on_veto,
            self.cached_live_pose(),
            false,
            deadline,
            cancel,
        )
        .await
    }

    async fn retrace_trail_goto(
        &mut self,
        explicit_goal: Option<(Point, f64)>,
        default_standoff_m: f64,
        max_legs: usize,
        dry_run: bool,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let initial_scene = self.get_scene(deadline, cancel.clone()).await?;
        if initial_scene.trail.is_empty() {
            return Ok(veto("no_trail_available"));
        }
        let (raw_goal, eff_standoff) = match explicit_goal {
            Some(pair) => pair,
            None => (initial_scene.trail[0], default_standoff_m),
        };
        if initial_scene.pose.position.distance(raw_goal) <= eff_standoff.max(0.08) {
            return Ok(json!({
                "ok": true,
                "mode": "trail_retrace",
                "dry_run": dry_run,
                "arrived": true,
                "already_at_goal": true,
                "legs_completed": 0,
                "legs_planned": 0,
                "distance_m": 0.0,
                "remaining_m": round_mm(initial_scene.pose.position.distance(raw_goal)),
                "pose": initial_scene.pose,
            }));
        }

        let TrailLegPlan {
            legs,
            waypoints: full_waypoints,
            total_length_m,
            truncated,
        } = match plan_trail_legs(
            initial_scene.pose.position,
            &initial_scene.trail,
            Some(&initial_scene),
            explicit_goal.map(|(p, _)| p),
            eff_standoff,
            max_legs,
        ) {
            Ok(plan) => plan,
            Err(reason) => return Ok(veto(reason)),
        };

        let world_waypoints_json: Vec<[f64; 2]> = full_waypoints
            .iter()
            .map(|p| [round_mm(p.x_m), round_mm(p.y_m)])
            .collect();
        let final_goal = full_waypoints.last().copied().unwrap_or(raw_goal);
        let plan_json = json!({
            "goal_world": [round_mm(final_goal.x_m), round_mm(final_goal.y_m)],
            "world_waypoints": world_waypoints_json,
            "total_length_m": round_mm(total_length_m),
            "legs": legs.len(),
            "truncated": truncated,
        });

        if dry_run {
            let source = if self.sim.is_some() {
                "simulated"
            } else {
                "live"
            };
            return Ok(json!({
                "ok": true,
                "mode": "trail_retrace",
                "dry_run": true,
                "source": source,
                "legs_planned": legs.len(),
                "total_length_m": round_mm(total_length_m),
                "truncated": truncated,
                "plan": plan_json,
            }));
        }

        if !self.allow_motion {
            return Ok(veto("motion_disabled"));
        }

        let mut legs_completed = 0usize;
        let mut distance_m = 0.0_f64;
        let mut aborted_reason: Option<String> = None;
        let mut last_pose = initial_scene.pose;
        let oled_home_pts: Vec<(f64, f64)> = std::iter::once((
            initial_scene.pose.position.x_m,
            initial_scene.pose.position.y_m,
        ))
        .chain(full_waypoints.iter().map(|p| (p.x_m, p.y_m)))
        .collect();

        for (leg_idx, leg_world) in legs.iter().enumerate() {
            if cancel.is_cancelled() || deadline <= Instant::now() {
                aborted_reason = Some("cancelled_or_deadline".into());
                break;
            }
            if (self.oled_supported || self.console_canvas_ready()) && oled_home_pts.len() >= 2 {
                let seg_idx = (leg_idx * (oled_home_pts.len() - 1) / legs.len().max(1))
                    .min(oled_home_pts.len().saturating_sub(2));
                let mode_tag = if explicit_goal.is_none() {
                    "HOME"
                } else {
                    "BACKTRK"
                };
                let leg_tag = format!("LEG {}/{}", leg_idx + 1, legs.len());
                let rem = Some((total_length_m - distance_m).max(0.0));
                if self.oled_supported {
                    let fb = super::oled_viz::render_route_progress_oled(
                        &oled_home_pts,
                        seg_idx,
                        0.15,
                        mode_tag,
                        &leg_tag,
                        rem,
                    );
                    self.push_oled_bitmap(&fb, deadline, cancel.clone()).await;
                }
                if self.console_canvas_ready() {
                    let scene = self.cached_scene().unwrap_or_else(|| initial_scene.clone());
                    let sub = match rem {
                        Some(m) => format!("{m:.2}M REMAINING"),
                        None => "NAVIGATING...".to_owned(),
                    };
                    let frame = super::console_viz::render_nav_map_console(
                        Some(&scene),
                        Some(last_pose),
                        &oled_home_pts,
                        seg_idx,
                        0.15,
                        true,
                        &format!("{mode_tag} {leg_tag}"),
                        &sub,
                    );
                    self.queue_console_canvas_activity(&frame, true, 30.0);
                }
            }
            let body = self.fetch_vitals(deadline, cancel.clone()).await?;
            if let Some(v) = self.motion_veto(&body) {
                aborted_reason = Some(v["reason"].as_str().unwrap_or("motion_vetoed").to_owned());
                break;
            }
            let map = self.get_scene(deadline, cancel.clone()).await?;
            last_pose = map.pose;
            if let Some(pin) = map.blocking_pin(leg_world, CLEARANCE + KEEP_OUT_MARGIN) {
                aborted_reason = Some(format!("obstacle_veto:{}", pin.label));
                break;
            }
            let local_pts = world_leg_to_local_waypoints(map.pose, leg_world);
            if local_pts.is_empty() {
                continue;
            }
            self.offered = None;
            let step_res = if let Some(sim) = &mut self.sim {
                sim.follow(leg_world)
            } else {
                match self
                    .dispatch_motion(
                        "/path",
                        json!({"waypoints": local_pts}),
                        false,
                        Some(map.pose),
                        leg_idx + 1 < legs.len() || truncated,
                        deadline,
                        cancel.clone(),
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(err) => {
                        aborted_reason = Some(err.to_string());
                        break;
                    }
                }
            };
            if let Some(cm) = step_res["travel_cm"].as_f64().filter(|v| v.is_finite()) {
                distance_m += cm / 100.0;
            }
            // Refresh settled pose even when a leg aborts partway (e.g. obstacle_veto near goal)
            // so `pose` and `remaining_m` reflect where Mouse actually stopped.
            if let Ok(after) = self.get_scene(deadline, cancel.clone()).await {
                last_pose = after.pose;
            }
            let ok = step_res["ok"].as_bool().unwrap_or(false);
            let stop_reason = step_res["stop_reason"].as_str().unwrap_or("");
            if !ok || (!stop_reason.is_empty() && stop_reason != "target_reached") {
                aborted_reason = Some(
                    step_res["stop_reason"]
                        .as_str()
                        .or_else(|| step_res["reason"].as_str())
                        .or_else(|| step_res["error"].as_str())
                        .unwrap_or("leg_failed")
                        .to_owned(),
                );
                break;
            }
            legs_completed += 1;
        }

        let remaining_m = last_pose.position.distance(final_goal);
        let arrived = aborted_reason.is_none() && !truncated && remaining_m <= 0.16;
        let source = if self.sim.is_some() {
            "simulated"
        } else {
            "live"
        };
        Ok(json!({
            "ok": aborted_reason.is_none(),
            "mode": "trail_retrace",
            "source": source,
            "arrived": arrived,
            "legs_completed": legs_completed,
            "legs_planned": legs.len(),
            "truncated": truncated,
            "distance_m": round_mm(distance_m),
            "remaining_m": round_mm(remaining_m),
            "aborted_reason": aborted_reason,
            "pose": last_pose,
            "plan": plan_json,
        }))
    }

    pub(super) async fn orbit_tool(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let dry_run = parse_opt_bool(args, "dry_run", false)?;
        let clockwise = parse_opt_bool(args, "clockwise", true)?;
        let radius_m = match args.get("radius_m") {
            None => None,
            Some(v) => {
                let r = v.as_f64().ok_or("radius_m must be a finite number")?;
                if !r.is_finite() || !(0.24..=0.60).contains(&r) {
                    return Err("radius_m must be in [0.24, 0.60]".into());
                }
                Some(r)
            }
        };

        let has_world = !args["x_m"].is_null() || !args["y_m"].is_null();
        let has_landmark = !args["landmark"].is_null();
        if usize::from(has_world) + usize::from(has_landmark) != 1 {
            return Err("provide either landmark or world (x_m, y_m)".into());
        }

        let mut payload = json!({
            "clockwise": clockwise,
            "dry_run": dry_run,
        });
        if let Some(r) = radius_m {
            payload["radius_m"] = json!(r);
        }

        enum OrbitCenter {
            World(Point),
            Landmark(String),
        }
        let center_arg = if has_landmark {
            let name = args["landmark"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 80)
                .ok_or("landmark must be a non-empty string (<= 80 chars)")?
                .to_owned();
            payload["landmark"] = json!(name);
            OrbitCenter::Landmark(name)
        } else {
            let x = args["x_m"].as_f64().ok_or("x_m must be finite")?;
            let y = args["y_m"].as_f64().ok_or("y_m must be finite")?;
            if !x.is_finite() || !y.is_finite() {
                return Err("x_m and y_m must be finite".into());
            }
            payload["x_m"] = json!(x);
            payload["y_m"] = json!(y);
            OrbitCenter::World(Point::new(x, y))
        };

        if !dry_run {
            if !self.allow_motion {
                return Ok(veto("motion_disabled"));
            }
            let body = self.fetch_vitals(deadline, cancel.clone()).await?;
            if let Some(v) = self.motion_veto(&body) {
                return Ok(v);
            }
        }

        if let Some(sim) = &mut self.sim {
            let (center, obj_r) = match center_arg {
                OrbitCenter::World(pt) => (pt, 0.032),
                OrbitCenter::Landmark(name) => {
                    let Some(pin) = sim
                        .pins
                        .iter()
                        .find(|p| p.label.eq_ignore_ascii_case(&name))
                    else {
                        return Ok(
                            json!({"ok":false,"vetoed":true,"reason":"unknown_landmark","landmark":name}),
                        );
                    };
                    (pin.position, pin.radius_m)
                }
            };
            let world_pts = match sim.plan_orbit(center, obj_r, radius_m, clockwise) {
                Ok(pts) => pts,
                Err(msg) => {
                    return Ok(
                        json!({"ok":false,"vetoed":true,"reason":"orbit_unavailable","error":msg}),
                    );
                }
            };
            if dry_run {
                let visual = sim
                    .visual_check(&world_pts)
                    .unwrap_or_else(|| json!({"ok": true}));
                let mut total_m = 0.0;
                let mut prev = sim.pose.position;
                for &p in &world_pts {
                    total_m += prev.distance(p);
                    prev = p;
                }
                return Ok(json!({
                    "ok": true,
                    "dry_run": true,
                    "source": "simulated",
                    "plan": {
                        "waypoints": world_pts.len(),
                        "total_length_m": (total_m * 1000.).round() / 1000.,
                        "clockwise": clockwise,
                    },
                    "visual_check": visual,
                }));
            }
            self.offered = None;
            return Ok(sim.follow(&world_pts));
        }

        if dry_run {
            return self
                .dispatch_live_dry_run("/orbit", &payload, deadline, cancel)
                .await;
        }
        self.offered = None;
        self.dispatch_motion(
            "/orbit",
            payload,
            false,
            self.cached_live_pose(),
            false,
            deadline,
            cancel,
        )
        .await
    }

    pub(super) async fn drive_around_tool(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mode = match args.get("mode").and_then(Value::as_str).map(str::trim) {
            None | Some("") | Some("cruise") => "cruise",
            Some("explore") => "explore",
            Some(other) => {
                return Err(format!(
                    "invalid drive_around mode '{other}' (expected 'cruise' or 'explore')"
                )
                .into());
            }
        };
        let duration_s = match args.get("duration_s") {
            None => 20.0,
            Some(v) => {
                let d = v.as_f64().ok_or("duration_s must be a finite number")?;
                if !d.is_finite() || !(3.0..=45.0).contains(&d) {
                    return Err("duration_s must be in [3, 45]".into());
                }
                d
            }
        };
        let max_distance_m = match args.get("max_distance_m") {
            None => None,
            Some(v) => {
                let d = v.as_f64().ok_or("max_distance_m must be a finite number")?;
                if !d.is_finite() || !(0.2..=12.0).contains(&d) {
                    return Err("max_distance_m must be in [0.2, 12]".into());
                }
                Some(d)
            }
        };
        let speed_mps = match args.get("speed_mps") {
            None => 0.16,
            Some(v) => {
                let s = v.as_f64().ok_or("speed_mps must be a finite number")?;
                if !s.is_finite() || !(0.08..=0.20).contains(&s) {
                    return Err("speed_mps must be in [0.08, 0.20]".into());
                }
                s
            }
        };
        let home_radius_m = match args.get("home_radius_m") {
            None => None,
            Some(v) => {
                let r = v.as_f64().ok_or("home_radius_m must be a finite number")?;
                if !r.is_finite() || !(0.4..=6.0).contains(&r) {
                    return Err("home_radius_m must be in [0.4, 6]".into());
                }
                Some(r)
            }
        };

        if !self.allow_motion {
            return Ok(veto("motion_disabled"));
        }
        let body = self.fetch_vitals(deadline, cancel.clone()).await?;
        if let Some(v) = self.motion_veto(&body) {
            return Ok(v);
        }

        self.offered = None;
        if let Some(sim) = &mut self.sim {
            let start = sim.pose.position;
            let map = sim.map();
            let mut candidate_paths: Vec<Vec<Point>> = map
                .viewpoints
                .iter()
                .filter(|v| !v.path.is_empty())
                .map(|v| v.path.clone())
                .collect();
            for dist in [0.55_f64, 0.35] {
                for deg in [0.0_f64, 25.0, -25.0, 45.0, -45.0] {
                    let rad = deg.to_radians();
                    let goal = sim.pose.world(dist * rad.cos(), dist * rad.sin());
                    if let Some(p) = sim.plan(goal) {
                        candidate_paths.push(p);
                    }
                }
            }
            let mut first_veto: Option<Value> = None;
            let mut chosen: Option<Vec<Point>> = None;
            for path in candidate_paths {
                if home_radius_m.is_some_and(|rad| path.iter().any(|p| p.distance(start) > rad)) {
                    continue;
                }
                let mut len = 0.0;
                let mut prev = start;
                for &pt in &path {
                    len += prev.distance(pt);
                    prev = pt;
                }
                if max_distance_m.is_some_and(|lim| len > lim) {
                    continue;
                }
                if let Some(veto_v) = sim.visual_check(&path) {
                    if first_veto.is_none() {
                        first_veto = Some(veto_v);
                    }
                    continue;
                }
                chosen = Some(path);
                break;
            }
            let Some(pts) = chosen else {
                if let Some(v) = first_veto {
                    return Ok(v);
                }
                let reason = if mode == "explore" {
                    "frontiers_complete"
                } else {
                    "no_clear_route"
                };
                return Ok(json!({
                    "ok": mode == "explore",
                    "source": "simulated",
                    "mode": mode,
                    "duration_s": duration_s,
                    "elapsed_s": 0.0,
                    "distance_m": 0.0,
                    "stop_reason": reason,
                    "settled": true,
                    "pose": sim.pose,
                }));
            };
            let res = sim.follow(&pts);
            if res["ok"] != true {
                return Ok(res);
            }
            let dist_m = res["travel_cm"].as_f64().unwrap_or(0.0) / 100.0;
            let elapsed_s = (dist_m / speed_mps).min(duration_s);
            let stop_reason = if mode == "explore" {
                "frontiers_complete"
            } else {
                "duration_complete"
            };
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "mode": mode,
                "duration_s": duration_s,
                "elapsed_s": (elapsed_s * 100.0).round() / 100.0,
                "distance_m": (dist_m * 1000.0).round() / 1000.0,
                "stop_reason": stop_reason,
                "settled": true,
                "pose": sim.pose,
            }));
        }

        let mut payload = json!({
            "mode": mode,
            "duration_s": duration_s,
            "speed_mps": speed_mps,
        });
        if let Some(d) = max_distance_m {
            payload["max_distance_m"] = json!(d);
        }
        if let Some(r) = home_radius_m {
            payload["home_radius_m"] = json!(r);
        }

        let (http_status, resp) = match self
            .live_post_motion("/roam", &payload, false, deadline, cancel.clone())
            .await?
        {
            LivePostOutcome::Rejected(v) => return Ok(v),
            LivePostOutcome::Accepted { status, body } => (status, body),
        };
        let roam = &resp["roam"];
        let roam_id = resp["roam_id"]
            .as_u64()
            .or_else(|| roam["id"].as_u64())
            .ok_or("missing accepted roam id")?;
        if http_status == 200 && roam["active"] == false {
            let status_obj = &resp["status"];
            let settled = status_obj.is_null() || is_consistent_idle(status_obj);
            if !settled {
                self.motion_dispatched = true;
                return Err(
                    "contradictory roam completion snapshot on POST /roam; inspect motion state"
                        .into(),
                );
            }
            self.motion_dispatched = false;
            let stop_reason = roam["last_stop_reason"]
                .as_str()
                .unwrap_or("frontiers_complete");
            return Ok(json!({
                "ok": matches!(stop_reason, "duration_complete" | "distance_complete" | "frontiers_complete"),
                "source": "live",
                "roam_id": roam_id,
                "mode": roam["mode"].as_str().unwrap_or(mode),
                "duration_s": roam["duration_s"].as_f64().unwrap_or(duration_s),
                "elapsed_s": roam["elapsed_s"].as_f64().unwrap_or(0.0),
                "distance_m": roam["distance_m"].as_f64().unwrap_or(0.0),
                "stop_reason": stop_reason,
                "settled": true,
            }));
        }

        let roam_mode_label = if mode == "explore" {
            "EXPLORE"
        } else {
            "CRUISE"
        };
        let mut last_console_roam_push: Option<Instant> = None;
        if self.console_canvas_ready() {
            self.queue_console_roam_refresh(
                format!("{roam_mode_label} START"),
                "0.00M DRIVEN".to_owned(),
                30.0,
            );
            last_console_roam_push = Some(Instant::now());
        }

        loop {
            bounded(deadline, &cancel, async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(())
            })
            .await?;
            let status = self
                .live_get_json("/motion", deadline, cancel.clone())
                .await?;
            let r = &status["roam"];
            if r["id"] == roam_id && r["active"] == true {
                if self.console_canvas_ready()
                    && last_console_roam_push
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(1200))
                {
                    let elapsed_s = r["elapsed_s"].as_f64().unwrap_or(0.0);
                    let dist_m = r["distance_m"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0);
                    let sub = match dist_m {
                        Some(m) => format!("{m:.2}M DRIVEN"),
                        None => "LIVE ROOM MAP".to_owned(),
                    };
                    self.queue_console_roam_refresh(
                        format!("{roam_mode_label} {elapsed_s:.0}S"),
                        sub,
                        30.0,
                    );
                    last_console_roam_push = Some(Instant::now());
                }
                continue;
            }
            if r["id"] == roam_id && r["active"] == false {
                let settled = is_consistent_idle(&status);
                let consistent_terminal = settled
                    || is_consistent_manual_drive(&status)
                    || consistent_active_step_id(&status).is_some();
                if !consistent_terminal {
                    self.motion_dispatched = true;
                    return Err(
                        "contradictory motion snapshot: roam reported finished while supervisor state is ambiguous"
                            .into(),
                    );
                }
                self.motion_dispatched = false;
                let stop_reason = r["last_stop_reason"].as_str().unwrap_or("unknown");
                let ok = settled
                    && matches!(
                        stop_reason,
                        "duration_complete" | "distance_complete" | "frontiers_complete"
                    );
                if self.console_canvas_ready() {
                    let dist_m = r["distance_m"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0);
                    let (title, sub) = if ok {
                        (
                            format!("{roam_mode_label} DONE"),
                            match dist_m {
                                Some(m) => format!("{m:.2}M DRIVEN"),
                                None => "COMPLETE".to_owned(),
                            },
                        )
                    } else {
                        (
                            format!("{roam_mode_label} STOPPED"),
                            stop_reason.replace('_', " ").to_ascii_uppercase(),
                        )
                    };
                    self.queue_console_roam_refresh(title, sub, 25.0);
                }
                return Ok(json!({
                    "ok": ok,
                    "source": "live",
                    "roam_id": roam_id,
                    "mode": r["mode"].as_str().unwrap_or(mode),
                    "duration_s": r["duration_s"].as_f64().unwrap_or(duration_s),
                    "elapsed_s": r["elapsed_s"].as_f64().unwrap_or(0.0),
                    "distance_m": r["distance_m"].as_f64().unwrap_or(0.0),
                    "stop_reason": stop_reason,
                    "settled": settled,
                }));
            }
            let unrelated_or_idle = is_consistent_idle(&status)
                || is_consistent_manual_drive(&status)
                || consistent_active_step_id(&status).is_some()
                || (r["active"] == true && r["id"].as_u64().is_some_and(|other| other != roam_id));
            self.motion_dispatched = !unrelated_or_idle;
            return Err(
                "roam completion unconfirmed, inspect motion state before continuing".into(),
            );
        }
    }
}

struct TrailLegPlan {
    legs: Vec<Vec<Point>>,
    waypoints: Vec<Point>,
    total_length_m: f64,
    truncated: bool,
}

/// Verify that every map cell touching the swept capsule around `a -> b` is known `FREE`
/// and that no keep-out landmark blocks the segment.
fn segment_free_in_map(map: &SpatialMap, a: Point, b: Point, clearance_m: f64) -> bool {
    if !a.finite() || !b.finite() {
        return false;
    }
    if map
        .landmarks
        .iter()
        .any(|pin| pin.blocks(a, b, CLEARANCE + KEEP_OUT_MARGIN))
    {
        return false;
    }
    let pad = clearance_m + 0.5 * map.cell_m;
    let min_x = a.x_m.min(b.x_m) - pad;
    let max_x = a.x_m.max(b.x_m) + pad;
    let min_y = a.y_m.min(b.y_m) - pad;
    let max_y = a.y_m.max(b.y_m) + pad;
    let c0 = ((min_x - map.min_x_m) / map.cell_m).floor() as isize;
    let c1 = ((max_x - map.min_x_m) / map.cell_m).floor() as isize;
    let r0 = ((min_y - map.min_y_m) / map.cell_m).floor() as isize;
    let r1 = ((max_y - map.min_y_m) / map.cell_m).floor() as isize;
    if c0 < 0 || r0 < 0 || c1 >= map.cols as isize || r1 >= map.rows as isize {
        return false;
    }
    for r in r0..=r1 {
        for c in c0..=c1 {
            let center = Point::new(
                map.min_x_m + (c as f64 + 0.5) * map.cell_m,
                map.min_y_m + (r as f64 + 0.5) * map.cell_m,
            );
            if center.segment_distance(a, b) <= pad
                && map.cells[r as usize * map.cols + c as usize] != FREE
            {
                return false;
            }
        }
    }
    true
}

/// Return true if any `OCCUPIED` cell lies within `margin_m + 0.5 * cell_m` of segment `a -> b`.
fn segment_hits_occupied(map: &SpatialMap, a: Point, b: Point, margin_m: f64) -> bool {
    let pad = margin_m + 0.5 * map.cell_m;
    let min_x = a.x_m.min(b.x_m) - pad;
    let max_x = a.x_m.max(b.x_m) + pad;
    let min_y = a.y_m.min(b.y_m) - pad;
    let max_y = a.y_m.max(b.y_m) + pad;
    let c0 = (((min_x - map.min_x_m) / map.cell_m).floor() as isize).max(0);
    let c1 = (((max_x - map.min_x_m) / map.cell_m).floor() as isize).min(map.cols as isize - 1);
    let r0 = (((min_y - map.min_y_m) / map.cell_m).floor() as isize).max(0);
    let r1 = (((max_y - map.min_y_m) / map.cell_m).floor() as isize).min(map.rows as isize - 1);
    if c0 > c1 || r0 > r1 {
        return false;
    }
    for r in r0..=r1 {
        for c in c0..=c1 {
            if map.cells[r as usize * map.cols + c as usize] != OCCUPIED {
                continue;
            }
            let center = Point::new(
                map.min_x_m + (c as f64 + 0.5) * map.cell_m,
                map.min_y_m + (r as f64 + 0.5) * map.cell_m,
            );
            if center.segment_distance(a, b) <= pad {
                return true;
            }
        }
    }
    false
}

/// Prune genuine backtracking loops / dead-end excursions from a trail while preserving
/// non-looping turns (like 90° L-corners around obstacles, where `arc / d <= sqrt(2) < 1.8`).
fn prune_trail_loops(raw: &[Point], map: Option<&SpatialMap>) -> Vec<Point> {
    if raw.len() <= 2 {
        return raw.to_vec();
    }
    let mut cum = Vec::with_capacity(raw.len());
    cum.push(0.0_f64);
    for w in raw.windows(2) {
        cum.push(cum.last().unwrap() + w[0].distance(w[1]));
    }
    // Chassis footprints overlap at <= 0.20 m (still refuses occupied walls in the map);
    // wider shortcuts up to 0.75 m require the full swept segment to lie inside mapped FREE space.
    const FOOTPRINT_JOIN_M: f64 = 0.20;
    const FREE_SHORTCUT_MAX_M: f64 = 0.75;
    const MIN_DETOUR_RATIO: f64 = 1.8;
    const MIN_SAVINGS_M: f64 = 0.25;

    let mut out = Vec::with_capacity(raw.len());
    out.push(raw[0]);
    let mut i = 0usize;
    while i + 1 < raw.len() {
        let mut next_i = i + 1;
        for j in ((i + 2)..raw.len()).rev() {
            let d = raw[i].distance(raw[j]);
            let arc = cum[j] - cum[i];
            if arc < MIN_DETOUR_RATIO * d || arc - d < MIN_SAVINGS_M {
                continue;
            }
            if map.is_some_and(|m| {
                m.landmarks
                    .iter()
                    .any(|pin| pin.blocks(raw[i], raw[j], CLEARANCE + KEEP_OUT_MARGIN))
            }) {
                continue;
            }
            let allowed = (d <= FOOTPRINT_JOIN_M
                && !map.is_some_and(|m| segment_hits_occupied(m, raw[i], raw[j], 0.05)))
                || (d <= FREE_SHORTCUT_MAX_M
                    && map.is_some_and(|m| segment_free_in_map(m, raw[i], raw[j], CLEARANCE)));
            if allowed {
                next_i = j;
                break;
            }
        }
        out.push(raw[next_i]);
        i = next_i;
    }
    out
}

/// Build bounded, single-step-safe backtrack legs along a previously driven trail.
fn plan_trail_legs(
    current_pos: Point,
    trail: &[Point],
    map: Option<&SpatialMap>,
    explicit_goal: Option<Point>,
    standoff_m: f64,
    max_legs: usize,
) -> std::result::Result<TrailLegPlan, &'static str> {
    if trail.is_empty() {
        return Err("no_trail_available");
    }
    let nearest_idx = |pt: Point| -> (usize, f64) {
        trail
            .iter()
            .enumerate()
            .map(|(i, &p)| (i, p.distance(pt)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
    };
    let (cur_idx, cur_dist) = nearest_idx(current_pos);
    if cur_dist > 0.75 {
        return Err("pose_far_from_trail");
    }
    let (goal_idx, tail_goal) = match explicit_goal {
        None => (0usize, trail[0]),
        Some(goal) => {
            let (idx, d) = nearest_idx(goal);
            if d > 0.75 {
                return Err("goal_not_near_trail");
            }
            (idx, goal)
        }
    };

    // Walk along trail indices from cur_idx toward goal_idx.
    let mut raw = Vec::new();
    raw.push(current_pos);
    if cur_idx >= goal_idx {
        for &p in trail[goal_idx..=cur_idx].iter().rev() {
            if raw.last().is_none_or(|last| last.distance(p) > 0.01) {
                raw.push(p);
            }
        }
    } else {
        for &p in &trail[cur_idx..=goal_idx] {
            if raw.last().is_none_or(|last| last.distance(p) > 0.01) {
                raw.push(p);
            }
        }
    }
    if raw
        .last()
        .is_none_or(|last| last.distance(tail_goal) >= 0.05)
    {
        raw.push(tail_goal);
    }

    // Trim end by standoff_m if requested.
    if standoff_m > 0.02 {
        while raw.len() > 1 {
            let last = *raw.last().unwrap();
            if last.distance(tail_goal) >= standoff_m {
                break;
            }
            let prev = raw[raw.len() - 2];
            if prev.distance(tail_goal) >= standoff_m {
                let d_prev = prev.distance(tail_goal);
                let d_last = last.distance(tail_goal);
                let span = (d_prev - d_last).max(1e-6);
                let t = ((d_prev - standoff_m) / span).clamp(0.0, 1.0);
                *raw.last_mut().unwrap() = Point::new(
                    prev.x_m + (last.x_m - prev.x_m) * t,
                    prev.y_m + (last.y_m - prev.y_m) * t,
                );
                break;
            }
            raw.pop();
        }
    }

    let raw = prune_trail_loops(&raw, map);

    // Simplify breadcrumbs while keeping >= 0.08 m spacing and corners.
    let mut crumbs: Vec<Point> = Vec::new();
    let mut anchor = current_pos;
    for (idx, &pt) in raw.iter().enumerate() {
        let is_last = idx + 1 == raw.len();
        let d = anchor.distance(pt);
        if d >= 0.08 || (is_last && d >= 0.055) {
            crumbs.push(pt);
            anchor = pt;
        }
    }
    if crumbs.is_empty() {
        return Err("already_within_standoff");
    }

    // Subdivide any unusually long gap (> 0.95 m) so every leg stays within single-step radius.
    let mut subdivided = Vec::with_capacity(crumbs.len());
    let mut prev = current_pos;
    for pt in crumbs {
        let d = prev.distance(pt);
        if d > 0.95 {
            let steps = (d / 0.85).ceil() as usize;
            for k in 1..=steps {
                let t = k as f64 / steps as f64;
                subdivided.push(Point::new(
                    prev.x_m + (pt.x_m - prev.x_m) * t,
                    prev.y_m + (pt.y_m - prev.y_m) * t,
                ));
            }
        } else {
            subdivided.push(pt);
        }
        prev = pt;
    }

    // Group into <= max_legs bounded legs respecting single-step limits (<= 1.05 m radius,
    // <= 1.95 m total leg length, <= 8 waypoints per leg).
    const MAX_LEG_RADIUS_M: f64 = 1.05;
    const MAX_LEG_LEN_M: f64 = 1.95;
    const MAX_LEG_PTS: usize = 8;

    let mut legs: Vec<Vec<Point>> = Vec::new();
    let mut leg_origin = current_pos;
    let mut cur_leg: Vec<Point> = Vec::new();
    let mut cur_leg_len = 0.0_f64;
    let mut cur_prev = current_pos;
    let mut truncated = false;

    for pt in subdivided {
        let seg = cur_prev.distance(pt);
        if seg < 0.055 {
            continue;
        }
        let rad = leg_origin.distance(pt);
        let fits = rad <= MAX_LEG_RADIUS_M
            && cur_leg_len + seg <= MAX_LEG_LEN_M
            && cur_leg.len() < MAX_LEG_PTS;
        if !fits && !cur_leg.is_empty() {
            legs.push(std::mem::take(&mut cur_leg));
            if legs.len() >= max_legs {
                truncated = true;
                break;
            }
            leg_origin = cur_prev;
            cur_leg_len = 0.0;
        }
        let seg_now = cur_prev.distance(pt);
        cur_leg.push(pt);
        cur_leg_len += seg_now;
        cur_prev = pt;
    }
    if !cur_leg.is_empty() {
        if legs.len() < max_legs {
            legs.push(cur_leg);
        } else {
            truncated = true;
        }
    }
    if legs.is_empty() {
        return Err("already_within_standoff");
    }

    let mut flat = Vec::new();
    let mut total_m = 0.0;
    let mut p_prev = current_pos;
    for leg in &legs {
        for &p in leg {
            total_m += p_prev.distance(p);
            p_prev = p;
            flat.push(p);
        }
    }
    Ok(TrailLegPlan {
        legs,
        waypoints: flat,
        total_length_m: total_m,
        truncated,
    })
}

fn world_leg_to_local_waypoints(pose: MapPose, leg_world: &[Point]) -> Vec<Waypoint> {
    let mut out = Vec::with_capacity(leg_world.len());
    let mut prev = (0.0_f64, 0.0_f64);
    for &p in leg_world {
        let (dx_m, dy_m) = pose.local(p);
        if !dx_m.is_finite() || !dy_m.is_finite() {
            continue;
        }
        let seg = (dx_m - prev.0).hypot(dy_m - prev.1);
        let rad = dx_m.hypot(dy_m);
        if seg >= 0.055 && rad <= 1.18 && out.len() < 12 {
            out.push(Waypoint {
                dx_m: round_mm(dx_m),
                dy_m: round_mm(dy_m),
            });
            prev = (dx_m, dy_m);
        }
    }
    out
}

fn extract_world_route_points(
    endpoint: &str,
    payload: &Value,
    plan: Option<&Value>,
    start_pose: Option<MapPose>,
) -> Option<(Vec<(f64, f64)>, f64)> {
    if !matches!(endpoint, "/goto" | "/path" | "/orbit") {
        return None;
    }
    let mut pts: Vec<(f64, f64)> = Vec::new();
    if let Some(p) = plan
        && let Some(arr) = p.get("world_waypoints").and_then(Value::as_array)
    {
        for item in arr {
            if let Some(pair) = item.as_array()
                && let (Some(x), Some(y)) = (
                    pair.first().and_then(Value::as_f64),
                    pair.get(1).and_then(Value::as_f64),
                )
                && x.is_finite()
                && y.is_finite()
            {
                pts.push((x, y));
            }
        }
    }
    if pts.len() < 2 {
        let origin = start_pose.unwrap_or_default();
        let local_arr = plan
            .and_then(|p| p.get("local_waypoints").and_then(Value::as_array))
            .or_else(|| payload.get("waypoints").and_then(Value::as_array));
        if let Some(arr) = local_arr {
            pts.clear();
            pts.push((origin.position.x_m, origin.position.y_m));
            for item in arr {
                if let (Some(dx), Some(dy)) = (
                    item.get("dx_m").and_then(Value::as_f64),
                    item.get("dy_m").and_then(Value::as_f64),
                ) && dx.is_finite()
                    && dy.is_finite()
                {
                    let wp = origin.world(dx, dy);
                    pts.push((wp.x_m, wp.y_m));
                }
            }
        }
    }
    if pts.len() < 2 {
        return None;
    }
    let mut total = 0.0;
    for w in pts.windows(2) {
        total += (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
    }
    Some((pts, total))
}

fn extract_oled_route_points(
    endpoint: &str,
    payload: &Value,
    plan: Option<&Value>,
) -> Option<(Vec<(f64, f64)>, f64)> {
    if !matches!(endpoint, "/goto" | "/path" | "/orbit") {
        return None;
    }
    let mut pts: Vec<(f64, f64)> = Vec::new();
    if let Some(p) = plan {
        if let Some(arr) = p.get("world_waypoints").and_then(Value::as_array) {
            for item in arr {
                if let Some(pair) = item.as_array()
                    && let (Some(x), Some(y)) = (
                        pair.first().and_then(Value::as_f64),
                        pair.get(1).and_then(Value::as_f64),
                    )
                    && x.is_finite()
                    && y.is_finite()
                {
                    pts.push((x, y));
                }
            }
        }
        if pts.len() < 2
            && let Some(arr) = p.get("local_waypoints").and_then(Value::as_array)
        {
            pts.clear();
            pts.push((0.0, 0.0));
            for item in arr {
                if let (Some(dx), Some(dy)) = (
                    item.get("dx_m").and_then(Value::as_f64),
                    item.get("dy_m").and_then(Value::as_f64),
                ) && dx.is_finite()
                    && dy.is_finite()
                {
                    pts.push((dx, dy));
                }
            }
        }
    }
    if pts.len() < 2
        && let Some(arr) = payload.get("waypoints").and_then(Value::as_array)
    {
        pts.clear();
        pts.push((0.0, 0.0));
        for item in arr {
            if let (Some(dx), Some(dy)) = (
                item.get("dx_m").and_then(Value::as_f64),
                item.get("dy_m").and_then(Value::as_f64),
            ) && dx.is_finite()
                && dy.is_finite()
            {
                pts.push((dx, dy));
            }
        }
    }
    if pts.len() < 2 {
        return None;
    }
    let mut total = 0.0;
    for w in pts.windows(2) {
        total += (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
    }
    Some((pts, total))
}

fn estimate_segment_fraction(
    pts: &[(f64, f64)],
    active_seg: usize,
    remaining_m: Option<f64>,
    total_len: f64,
) -> f64 {
    let Some(rem) = remaining_m else {
        return 0.5;
    };
    if pts.len() < 2 || total_len <= 1e-4 {
        return 0.5;
    }
    let seg_len = (pts[active_seg + 1].0 - pts[active_seg].0)
        .hypot(pts[active_seg + 1].1 - pts[active_seg].1);
    if seg_len <= 1e-4 {
        return 0.5;
    }
    let mut tail_after_active = 0.0;
    for w in pts[active_seg + 1..].windows(2) {
        tail_after_active += (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
    }
    let rem_in_seg = (rem - tail_after_active).clamp(0.0, seg_len);
    (1.0 - rem_in_seg / seg_len).clamp(0.0, 1.0)
}
