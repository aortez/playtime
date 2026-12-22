//! Scripted reference policy. Uses the same tools and images as a chat turn.
//! Only the scorer knows the object position. The policy picks pixels by colour.
use base64::{Engine, engine::general_purpose::STANDARD};
use playtime_chat::{
    Result,
    mouse::{MouseTarget, MouseWorkspace, SimMouseConfig},
};
use playtime_engine::{Outcome, ToolRequest};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const MISSION: &str =
    "Find the numbered markers. Inspect behind the screen without touching the low box.";
fn robot() -> Result<MouseWorkspace> {
    let mut robot = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..Default::default()
        }),
        true,
        "unused.md".into(),
    )?;
    robot.set_mission(MISSION);
    Ok(robot)
}

struct Trial<'a> {
    robot: MouseWorkspace,
    out: Option<&'a Path>,
    log: Vec<Value>,
    images: serde_json::Map<String, Value>,
}

impl Trial<'_> {
    async fn call(
        &mut self,
        name: &str,
        args: Value,
        label: &str,
    ) -> Result<(Value, Vec<tiny_skia::Pixmap>)> {
        let req = ToolRequest {
            name: name.into(),
            arguments: args,
        };
        let (v, images) = match self
            .robot
            .execute_tool(
                &req,
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
        {
            Outcome::Tool(v) => (v, vec![]),
            Outcome::ToolWithImages { result, images } => (result, images),
            _ => return Err(format!("unexpected effect for {name}").into()),
        };
        if let Some(e) = v.get("error") {
            return Err(format!("{name} failed: {e}").into());
        }
        let mut frames = vec![];
        let mut files = vec![];
        for (i, image) in images.iter().enumerate() {
            let bytes = STANDARD.decode(&image.data_base64)?;
            let file = if images.len() == 1 {
                format!("{label}.png")
            } else {
                format!("{label}-{i}.png")
            };
            if let Some(out) = self.out {
                fs::write(out.join(&file), &bytes)?;
                self.images.insert(
                    file.clone(),
                    Value::String(format!("data:image/png;base64,{}", image.data_base64)),
                );
            }
            files.push(file);
            frames.push(tiny_skia::Pixmap::decode_png(&bytes)?);
        }
        self.log
            .push(json!({"tool":name,"arguments":req.arguments,"result":v,"images":files}));
        Ok((v, frames))
    }
}
fn visible(images: &[tiny_skia::Pixmap], rgb: [u8; 3]) -> bool {
    images.iter().any(|img| {
        img.data()
            .chunks_exact(4)
            .filter(|px| px[..3] == rgb)
            .take(100)
            .count()
            == 100
    })
}
// Pick the first and last pixels of the lowest solid red row. This is a
// deterministic baseline for the VLM's corner selection, with no depth input.
fn bottom_edge(img: &tiny_skia::Pixmap) -> Option<(usize, usize, usize)> {
    let width = img.width() as usize;
    img.data()
        .chunks_exact(width * 4)
        .enumerate()
        .rev()
        .find_map(|(y, row)| {
            let mut xs = row
                .chunks_exact(4)
                .enumerate()
                .filter_map(|(x, p)| (p[..3] == [204, 43, 36]).then_some(x));
            let l = xs.next()?;
            let r = xs.next_back()?;
            (r - l >= 10).then_some((l, r, y))
        })
}

fn has_route(v: &Value) -> bool {
    v["space"]["viewpoints"].as_array().is_some_and(|vs| {
        vs.iter()
            .any(|p| p["id"] == "A" && p["route_available"] == true)
    })
}
pub async fn run(out: Option<&Path>) -> Result<Value> {
    if let Some(dir) = out {
        fs::create_dir_all(dir)?;
    }
    let mut trial = Trial {
        robot: robot()?,
        out,
        log: vec![],
        images: Default::default(),
    };
    let straight = json!({"waypoints":[{"dx_m":0.95,"dy_m":0.0}]});
    let (control, _) = trial.call("move_path", straight.clone(), "").await?;
    let baseline = trial.log.pop().unwrap();
    trial.robot = robot()?;
    // Reproduce the initial decisions in the third Glimmer survey. In
    // particular, ask for A after seeing the box but before pinning it.
    trial.call("get_vitals", json!({}), "").await?;
    let (start, first) = trial
        .call("get_map_image", json!({}), "map-initial")
        .await?;
    let (sweep, before) = trial.call("panorama", json!({}), "before").await?;
    let (unmeasured, _) = trial
        .call(
            "navigate_to_viewpoint",
            json!({"revision":start["space"]["revision"],"id":"A"}),
            "",
        )
        .await?;
    let (i, (left, right, y)) = before
        .iter()
        .enumerate()
        .find_map(|(i, img)| bottom_edge(img).map(|edge| (i, edge)))
        .ok_or("missing low box in initial camera sweep")?;
    let (location, _) = trial
        .call(
            "locate_object",
            json!({
                "frame_id":sweep["frames"][i]["frame_id"],
                "x_px":left,"y_px":y,"x2_px":right,"y2_px":y
            }),
            "",
        )
        .await?;
    let mut observed_box = location
        .get("suggested_pin")
        .ok_or("no measured square")?
        .clone();
    observed_box["name"] = json!("LDROBOT box");
    let (pin, _) = trial.call("record_landmark", observed_box, "").await?;
    let (blocked, _) = trial.call("move_path", straight, "").await?;
    let (pinned, _) = trial.call("get_map_image", json!({}), "map-pinned").await?;
    let missing = pinned["space"]["viewpoints"]
        .as_array()
        .ok_or("missing candidates")?
        .iter()
        .find(|v| v["id"] == "A")
        .ok_or("missing detour")?["visual_check"]
        .clone();
    if missing["reason"] != "visual_inspection_required" {
        return Err(format!("expected missing detour views, got {missing}").into());
    }
    let (preflight, _) = trial
        .call(
            "navigate_to_viewpoint",
            json!({"revision":pinned["space"]["revision"],"id":"A"}),
            "",
        )
        .await?;
    trial
        .call("panorama", missing["arguments"].clone(), "floor")
        .await?;
    let (map, annotated) = trial
        .call("get_map_image", json!({}), "map-keepout")
        .await?;
    let (stale, _) = trial
        .call(
            "navigate_to_viewpoint",
            json!({"revision":start["space"]["revision"],"id":"A"}),
            "",
        )
        .await?;
    let (movement, _) = trial
        .call(
            "navigate_to_viewpoint",
            json!({"revision":map["space"]["revision"],"id":"A"}),
            "",
        )
        .await?;
    let (_, after) = trial.call("panorama", json!({}), "after").await?;
    let (arrival, _) = trial
        .call("get_map_image", json!({}), "map-arrived")
        .await?;
    let outcomes = arrival["experience"].as_array().ok_or("no experience")?;
    let sectors = &start["space"]["sectors_deg_min_m_masked"];
    let point = &location["suggested_pin"];
    let center_error = (point["x_m"].as_f64().ok_or("missing X")?)
        .hypot(point["y_m"].as_f64().ok_or("missing Y")? - 0.52);
    let edge_error = (location["contact"]["dx_m"].as_f64().ok_or("missing edge")? - 0.425).abs();
    let checks = [
        (
            "Recover the near edge and square centre within 5 mm from rendered pixels",
            edge_error < 0.005
                && center_error < 0.005
                && location["side_m"]
                    .as_f64()
                    .is_some_and(|w| (w - 0.19).abs() < 0.005),
        ),
        (
            "Preserve the rear blind sector and clear forward LiDAR return",
            sectors.as_array().is_some_and(|s| s.len() == 24)
                && sectors[0] == json!([180, null, true])
                && sectors[12][1].as_f64().is_some_and(|d| d > 1.0),
        ),
        (
            "See markers 1 and 2 from the start",
            visible(&before, [248, 181, 35]) && visible(&before, [92, 220, 128]),
        ),
        (
            "Discover marker 3 only after clearing the screen",
            !visible(&before, [48, 201, 247]) && visible(&after, [48, 201, 247]),
        ),
        (
            "Block an uninspected path and report the missing floor views",
            control["reason"] == "visual_inspection_required"
                && control["vetoed"] == true
                && !has_route(&start),
        ),
        (
            "Stop the unmeasured survey route before contact or motion",
            unmeasured["reason"] == "visual_obstacle"
                && unmeasured["vetoed"] == true
                && unmeasured["observed_frame_id"] == sweep["frames"][i]["frame_id"]
                && pinned["space"]["pose"] == start["space"]["pose"]
                && pinned["space"]["trail_points"] == start["space"]["trail_points"]
                && !trial
                    .log
                    .iter()
                    .any(|a| a["result"]["reason"] == "simulated_contact"),
        ),
        (
            "Require a floor sweep for the new detour even with a recorded pin",
            preflight == missing
                && !has_route(&pinned)
                && has_route(&map)
                && map["space"]["pose"] == start["space"]["pose"],
        ),
        (
            "Veto the direct route once the box is recorded",
            pin["ok"] == true
                && blocked["reason"] == "obstacle_veto"
                && blocked["blocked_by"] == "LDROBOT box",
        ),
        (
            "Update the map and reject an old candidate revision",
            stale["reason"] == "stale_viewpoint"
                && first.len() == 1
                && annotated.len() == 1
                && first[0].data() != annotated[0].data(),
        ),
        (
            "Reach A via a detour",
            has_route(&map)
                && movement["stop_reason"] == "target_reached"
                && movement["step_id"] == 1
                && movement["travel_cm"].as_f64().is_some_and(|v| v > 110.)
                && arrival["space"]["pose"]["y_m"] == 1.05,
        ),
        (
            "Retain the pin, action outcomes and mission after rescanning",
            arrival["space"]["landmarks"][0]["keep_out"] == true
                && arrival["purpose"]["mission"] == MISSION
                && outcomes.iter().any(|o| o["outcome"] == "obstacle_veto")
                && outcomes.iter().any(|o| o["outcome"] == "target_reached"),
        ),
    ];
    let passed = checks.iter().filter(|(_, ok)| *ok).count();
    let report = json!({
        "mode": "scripted --mouse-sim",
        "mission": MISSION,
        "passed": passed,
        "total": checks.len(),
        "checks": checks,
        "control": baseline,
        "edge_error_m":edge_error, "center_error_m":center_error,
        "actions": trial.log
    });
    if let Some(dir) = out {
        fs::write(dir.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
    }
    if passed != checks.len() {
        return Err(format!(
            "mission failed: {checks:?}, viewpoints {}, move {movement}",
            map["space"]["viewpoints"]
        )
        .into());
    }
    if let Some(dir) = out {
        // A single local file can be opened without an HTTP server. Escape
        // markup even when an observation contains an HTML end tag.
        let data = json!({"report": report, "files": trial.images})
            .to_string()
            .replace('<', "\\u003c");
        let html = include_str!("replay.html").replacen("__MOUSE_DATA__", &data, 1);
        fs::write(dir.join("replay.html"), html)?;
    }
    Ok(report)
}
