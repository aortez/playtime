//! Exercise the real HTTP adapter against a private, scripted loopback listener.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

struct Reply {
    route: &'static str,
    status: u16,
    seq: Option<u64>,
    bytes: Vec<u8>,
}

fn reply(route: &'static str, body: Value) -> Reply {
    Reply {
        route,
        status: 200,
        seq: None,
        bytes: body.to_string().into_bytes(),
    }
}
fn frame(seq: u64) -> Reply {
    Reply {
        route: "GET /snapshot.jpg",
        status: 200,
        seq: Some(seq),
        bytes: vec![
            255, 216, 255, 192, 0, 11, 8, 0, 48, 0, 64, 1, 1, 17, 0, 255, 217,
        ],
    }
}
async fn fixture(script: Vec<Reply>) -> (MouseWorkspace, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut requests = vec![];
        for response in script {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(4), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim_end(), format!("{} HTTP/1.1", response.route));
            let mut len = 0;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    len = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).await.unwrap();
            if len > 0 {
                requests.push(serde_json::from_slice::<Value>(&body).unwrap());
            }
            let extra = response
                .seq
                .map(|s| format!("X-Frame-Seq: {s}\r\n"))
                .unwrap_or_default();
            let headers = format!(
                "HTTP/1.1 {} Response\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                response.status,
                response.bytes.len()
            );
            reader.write_all(headers.as_bytes()).await.unwrap();
            reader.write_all(&response.bytes).await.unwrap();
        }
        requests
    });
    (
        MouseWorkspace::open(MouseTarget::Live { base_url }, true, "unused".into()).unwrap(),
        server,
    )
}

async fn call(ws: &mut MouseWorkspace, name: &str, arguments: Value) -> Value {
    let req = ToolRequest {
        name: name.to_string(),
        arguments,
    };
    match ws
        .execute_tool(
            &req,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
    {
        Outcome::Tool(v) => v,
        Outcome::ToolWithImages { result, images } => {
            assert!(!images.is_empty());
            result
        }
        _ => panic!("unexpected outcome"),
    }
}
fn status() -> Reply {
    reply(
        "GET /status",
        json!({"power":{"state":"discharging","tether_state":"disconnected"},
        "hardware":{"camera":{"mount":"pan_tilt"}},
        "motion":{"motion_enabled":true,"mode":"idle","gimbal":{"pan_deg":-60,"tilt_deg":0}}}),
    )
}
fn snapshot(rev: u64, dx: f64) -> Vec<Reply> {
    let pose = json!({"x_m":0,"y_m":0,"heading_deg":90});
    vec![
        reply(
            "GET /map?cells=1",
            json!({"revision":rev,"pose":pose,"trail":[pose],
        "grid":{"cols":4,"rows":4,"min_x_m":-1.,"min_y_m":-1.,"cell_m":0.5,"cells":"#..............?"},
        "landmarks":[{"name":"marker","x_m":-0.5,"y_m":0.3,"radius_m":0.1,"low_obstacle":false}]}),
        ),
        reply(
            "GET /viewpoints",
            json!({"revision":rev,"pose":pose,"viewpoints":[{"id":"A",
            "pose":{"x_m":dx,"y_m":-0.2,"heading_deg":105},"path_world":[[0.,0.],[dx,-0.2]],"predicted_unknown_m2":0.5}]}),
        ),
    ]
}

fn fixed_status() -> Reply {
    reply(
        "GET /status",
        json!({"hardware":{"camera":{"mount":"fixed","projection_calibrated":false},
        "encoder_wheels":["front_left","front_right"]},"motion":{"motion_enabled":true,"gimbal":null}}),
    )
}

#[tokio::test]
async fn fixed_camera_is_read_only_and_maps_do_not_invent_optics() {
    let mut script = vec![
        fixed_status(),
        fixed_status(),
        fixed_status(),
        frame(10),
        frame(11),
        fixed_status(),
        fixed_status(),
        fixed_status(),
    ];
    script.extend(snapshot(1, 0.6));
    script.push(reply("GET /lidar/sectors", json!({"sectors":[]})));
    let (mut ws, server) = fixture(script).await;
    let v = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(v["camera_mount"], "fixed");
    assert!(v["gimbal_pan_deg"].is_null());
    assert_eq!(v["encoder_wheels"], json!(["front_left", "front_right"]));
    let info = call(&mut ws, "get_map_state", json!({})).await;
    assert_eq!(info["camera_mount"], "fixed");
    assert!(info["gimbal"].is_null());
    let view = call(&mut ws, "look", json!({})).await;
    assert_eq!(view["width"], 64, "{view}");
    assert!(view["pan_deg"].is_null() && view["tilt_deg"].is_null());
    for (tool, args) in [("look", json!({"pan_deg":0})), ("panorama", json!({}))] {
        let v = call(&mut ws, tool, args).await;
        assert!(v["error"].as_str().unwrap().contains("Fixed front"), "{v}");
    }
    let map = call(&mut ws, "get_map_image", json!({})).await;
    assert_eq!(map["body"]["camera_mount"], "fixed", "{map}");
    assert!(map["space"]["approx_horizontal_fov_deg"].is_null());
    assert!(map["space"]["camera_pan_deg"].is_null());
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn angles_alone_never_authorize_pan_or_center() {
    let (mut ws, server) = fixture(vec![reply(
        "GET /status",
        json!({"motion":{"gimbal":{"pan_deg":5,"tilt_deg":0}}}),
    )])
    .await;
    let v = call(&mut ws, "look", json!({"tilt_deg":0})).await;
    assert!(v["error"].as_str().unwrap().contains("unavailable"));
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn fixed_sim_rejects_sweeps_and_keeps_unobserved_floor_blocked() {
    let mut ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            fixed_camera: true,
            charging: false,
            tether_state: "disconnected".into(),
            ..Default::default()
        }),
        true,
        "unused".into(),
    )
    .unwrap();
    assert_eq!(ws.binding()["target"]["camera_mount"], "fixed");
    for (name, args) in [("look", json!({"tilt_deg":-20})), ("panorama", json!({}))] {
        assert_eq!(call(&mut ws, name, args).await["ok"], false);
    }
    let v = call(&mut ws, "look", json!({})).await;
    assert_eq!(v["frame_id"], 1);
    assert_eq!(v["camera_mount"], "fixed");
    let veto = call(&mut ws, "step", json!({"kind":"forward","distance_m":0.15})).await;
    assert_eq!(veto["vetoed"], true, "{veto}");
    assert_eq!(veto["reason"], "visual_coverage_unavailable", "{veto}");
    assert!(veto.get("next_tool").is_none());
    assert_eq!(ws.sim.unwrap().steps_executed, 0);
}

#[tokio::test]
async fn gimbal_uses_server_timing_and_a_new_frame() {
    assert_eq!(settle_ms((-60., -10.), (60., 0.), None), 1565);
    let (mut ws, server) = fixture(vec![
        status(),
        reply(
            "POST /gimbal",
            json!({
                "ok":true,"gimbal":{"pan_deg":90,"tilt_deg":5},"estimated_settle_ms":20
            }),
        ),
        frame(11),
        frame(11),
        frame(12),
    ])
    .await;
    let v = call(&mut ws, "look", json!({"pan_deg":120,"tilt_deg":5})).await;
    assert_eq!(v["pan_deg"], 90.);
    assert_eq!(v["settle_ms"], 20, "{v}");
    assert_eq!(v["width"], 64);
    assert_eq!(
        server.await.unwrap()[0],
        json!({"pan_deg":90.,"tilt_deg":5.})
    );
}

#[tokio::test]
async fn map_refresh_rejects_recycled_label_and_checks_motion_completion() {
    let mut script = vec![status()];
    script.extend(snapshot(1, 0.6));
    script.push(reply(
        "GET /lidar/sectors",
        json!({"scan_age_ms":17,"sectors":[{"bearing_deg":0,"min_m":1.8,"masked":false}]}),
    ));
    script.extend(snapshot(2, 0.3));
    script.extend(snapshot(3, 0.6));
    script.extend([status(),Reply{status:202,..reply("POST /path",json!({"ok":true,"step_id":7}))},
        reply("GET /motion",json!({"mode":"step","active_step_id":7,"last_step":{"step_id":6,"stop_reason":"target_reached","settled_at_rest":true}})),
        reply("GET /motion",json!({"mode":"idle","last_step":{"step_id":7,"stop_reason":"obstacle_veto","settled_at_rest":true}}))]);
    script.extend(snapshot(4, 0.6));
    script.push(reply("POST /landmarks", json!({"ok":true})));
    let (mut ws, server) = fixture(script).await;
    let m = call(&mut ws, "get_map_image", json!({})).await;
    assert_eq!(m["space"]["viewpoints"][0]["id"], "A", "{m}");
    assert_eq!(
        m["space"]["sectors_deg_min_m_masked"][0],
        json!([0, 1.8, false])
    );
    let args = json!({"revision":1,"id":"A"});
    let stale = call(&mut ws, "navigate_to_viewpoint", args.clone()).await;
    assert_eq!(stale["reason"], "stale_viewpoint");
    let v = call(&mut ws, "navigate_to_viewpoint", args).await;
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["step_id"], 7, "{v}");
    assert_eq!(v["stop_reason"], "obstacle_veto");
    let pin = call(
        &mut ws,
        "record_landmark",
        json!({"name":"box","dx_m":0.4,"dy_m":0.1,"radius_m":0.08,"low_obstacle":true}),
    )
    .await;
    assert_eq!(pin["ok"], true);
    let bodies = server.await.unwrap();
    let path = &bodies[0]["waypoints"];
    assert_eq!(path.as_array().unwrap().len(), 1);
    assert!((path[0]["dx_m"].as_f64().unwrap() - 0.6).abs() < 1e-9);
    assert!((path[0]["dy_m"].as_f64().unwrap() - 0.2).abs() < 1e-9);
    assert_eq!(bodies[1]["low_obstacle"], true);
    assert!((bodies[1]["x_m"].as_f64().unwrap() - 0.4).abs() < 1e-9);
    assert!((bodies[1]["y_m"].as_f64().unwrap() + 0.1).abs() < 1e-9);
}

#[tokio::test]
async fn ambiguous_request_stops_once_but_explicit_rejection_never_stops_another_driver() {
    let step = json!({"kind":"pivot","angle_deg":30});
    let (mut ws, server) = fixture(vec![
        status(),
        Reply {
            status: 409,
            ..reply("POST /step", json!({"error":"busy"}))
        },
        status(),
        reply("POST /step", json!({"ok":true})),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    let rejected = call(&mut ws, "step", step.clone()).await;
    assert_eq!(rejected["reason"], "supervisor_rejected");
    let uncertain = call(&mut ws, "step", step).await;
    assert_eq!(uncertain["ok"], false);
    assert!(!ws.motion_dispatched);
    assert_eq!(server.await.unwrap(), vec![json!({"move":"pivot:30.0"}); 2]);
}

#[tokio::test]
async fn path_limits_tether_and_landmark_protection() {
    let mut ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig::default()),
        false,
        "unused".into(),
    )
    .unwrap();
    let path = json!({"waypoints":[{"dx_m":0.15,"dy_m":0.}]});
    assert_eq!(
        call(&mut ws, "move_path", path.clone()).await["reason"],
        "motion_disabled"
    );
    ws.allow_motion = true;
    assert_eq!(
        call(&mut ws, "move_path", path.clone()).await["reason"],
        "tether_not_disconnected"
    );
    ws.sim.as_mut().unwrap().charging = false;
    ws.sim.as_mut().unwrap().tether_state = "unknown".into();
    assert_eq!(
        call(&mut ws, "move_path", path).await["reason"],
        "tether_not_disconnected"
    );
    ws.sim.as_mut().unwrap().tether_state = "disconnected".into();
    for waypoints in [
        json!([]),
        json!([{"dx_m":1.21,"dy_m":0.}]),
        json!([{"dx_m":0.02,"dy_m":0.}]),
        json!([{"dx_m":1.1,"dy_m":0.},{"dx_m":-1.,"dy_m":0.}]),
        json!(vec![json!({"dx_m":0.2,"dy_m":0.}); 13]),
    ] {
        assert_eq!(
            call(&mut ws, "move_path", json!({"waypoints":waypoints})).await["ok"],
            false
        );
    }
    assert_eq!(
        call(&mut ws, "step", json!({"kind":"pivot","angle_deg":90})).await["pose"]["heading_deg"],
        90.
    );
    let mut pin = json!({"name":"short box","bearing_deg":0.,"range_m":0.4,"radius_m":0.1,"low_obstacle":true});
    assert_eq!(
        call(&mut ws, "record_landmark", pin.clone()).await["landmark"]["x_m"],
        0.4
    );
    pin["low_obstacle"] = false.into();
    assert_eq!(call(&mut ws, "record_landmark", pin).await["ok"], false);
    assert_eq!(
        call(&mut ws, "step", json!({"kind":"forward","distance_m":0.20})).await["reason"],
        "obstacle_veto"
    );
    assert_eq!(ws.recent.len(), 8);
}

#[tokio::test]
async fn step_waits_for_actual_rest_and_records_uncertainty() {
    let (mut ws, server) = fixture(vec![
        status(),
        reply("POST /step", json!({"ok":true,"step_id":42})),
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":42, "stop_reason":"target_reached", "settled_at_rest":false
            }}),
        ),
    ])
    .await;
    let v = call(&mut ws, "step", json!({"kind":"pivot","angle_deg":-30})).await;
    assert_eq!(v["ok"], false);
    assert_eq!(ws.recent.back().unwrap()["settled"], false);
    assert_eq!(ws.recent.back().unwrap()["ok"], false);
    assert_eq!(server.await.unwrap()[0]["move"], "pivot:-30.0");
}

#[tokio::test]
async fn repeated_exposure_is_never_returned_as_fresh() {
    let mut script = vec![status()];
    script.extend((0..5).map(|_| frame(100)));
    let (mut ws, server) = fixture(script).await;
    let v = call(&mut ws, "look", json!({})).await;
    assert!(v["error"].as_str().unwrap().contains("stale frame"));
    server.await.unwrap();
}

#[tokio::test]
async fn locate_is_read_only_and_uses_the_requested_exposure() {
    let mut ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..Default::default()
        }),
        true,
        "unused".into(),
    )
    .unwrap();
    let pano = call(
        &mut ws,
        "panorama",
        json!({"angles_deg":[-120,0,120],"tilt_deg":-15}),
    )
    .await;
    assert_eq!(pano["gimbal_recentered"], true);
    for (i, side) in [(0, -1.), (2, 1.)] {
        assert_eq!(pano["frames"][i]["pan_deg"], side * 90.);
        let p = call(
            &mut ws,
            "locate_object",
            json!({
            "frame_id":pano["frames"][i]["frame_id"],"x_px":240,"y_px":145}),
        )
        .await;
        let y = p["contact"]["dy_m"].as_f64().unwrap();
        assert!((y - side * 0.2 / 15f64.to_radians().tan()).abs() < 1e-8);
        assert!(p.get("suggested_pin").is_none());
    }
    let mut click = json!({"frame_id":pano["frames"][1]["frame_id"],"x_px":240,"y_px":240});
    let shot = call(&mut ws, "look", json!({})).await;
    assert_eq!(
        call(&mut ws, "locate_object", click.clone()).await["reason"],
        "stale_or_unknown_frame"
    );
    click["frame_id"] = shot["frame_id"].clone();
    click["x2_px"] = json!(310);
    assert_eq!(
        call(&mut ws, "locate_object", click.clone()).await["reason"],
        "incomplete_pixel"
    );
    click["y2_px"] = json!(240);
    assert_eq!(
        call(&mut ws, "locate_object", click.clone()).await["reason"],
        "unconfirmed_edge"
    );
    let click = json!({"frame_id":shot["frame_id"],"x_px":165,"y_px":305,"x2_px":315,"y2_px":305});
    assert_eq!(
        call(&mut ws, "locate_object", click.clone()).await["suggested_pin"]["low_obstacle"],
        true
    );
    let sim = ws.sim.as_ref().unwrap();
    assert!(sim.pins.is_empty());
    assert_eq!(sim.revision, 1);
    assert_eq!(
        call(&mut ws, "step", json!({"kind":"pivot","angle_deg":30})).await["ok"],
        true
    );
    assert_eq!(
        call(&mut ws, "locate_object", click).await["reason"],
        "stale_or_unknown_frame"
    );
}

#[tokio::test]
async fn locate_never_uses_synthetic_optics_for_live_input() {
    let (mut ws, server) = fixture(vec![]).await;
    let result = call(
        &mut ws,
        "locate_object",
        json!({"frame_id":1,"x_px":240,"y_px":293}),
    )
    .await;
    assert_eq!(result, json!({"ok":false,"reason":"uncalibrated_camera"}));
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn approximate_clicks_refine_on_the_captured_pixels_at_different_angles() {
    let mut ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig::default()),
        false,
        "unused".into(),
    )
    .unwrap();
    // Include tilted, off-axis and near-bottom-of-frame faces. Keep the
    // clicks deliberately imprecise, like the first simulated VLM survey.
    for (pan, tilt, [x, y, u, v]) in [
        (0, 0, [185, 310, 335, 310]),
        (0, -20, [165, 195, 315, 195]),
        (12, -12, [92, 250, 247, 228]),
        (-14, -10, [245, 242, 410, 256]),
    ] {
        let look = call(&mut ws, "look", json!({"pan_deg":pan,"tilt_deg":tilt})).await;
        let m = call(
            &mut ws,
            "locate_object",
            json!({"frame_id":look["frame_id"],
            "x_px":x,"y_px":y,"x2_px":u,"y2_px":v}),
        )
        .await;
        assert_eq!(m["ok"], true, "{m}");
        let err = |p: &Value| (p["y_m"].as_f64().unwrap() - 0.52).hypot(p["x_m"].as_f64().unwrap());
        let refined = err(&m["suggested_pin"]);
        assert!(
            refined < 0.005 && refined < err(&m["unrefined_center"]),
            "{m}"
        );
    }
}

fn parked_sim() -> MouseWorkspace {
    MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..Default::default()
        }),
        true,
        "unused".into(),
    )
    .unwrap()
}

#[tokio::test]
async fn translation_needs_relevant_floor_views_at_the_current_pose() {
    let mut ws = parked_sim();
    let step = json!({"kind":"forward","distance_m":0.15});
    for args in [
        json!({"pan_deg":0,"tilt_deg":35}),
        json!({"pan_deg":-90,"tilt_deg":-20}),
        json!({"pan_deg":0,"tilt_deg":0}),
    ] {
        call(&mut ws, "look", args).await;
        let blocked = call(&mut ws, "step", step.clone()).await;
        assert_eq!(blocked["reason"], "visual_inspection_required", "{blocked}");
    }
    let rear = call(
        &mut ws,
        "move_path",
        json!({"waypoints":[{"dx_m":-0.3,"dy_m":0}]}),
    )
    .await;
    assert_eq!(rear["reason"], "visual_turn_required");
    assert_eq!(call(&mut ws, "stop", json!({})).await["ok"], true);
    call(&mut ws, "panorama", json!({"tilt_deg":-20})).await;
    let first = call(&mut ws, "step", step.clone()).await;
    assert_eq!(first["step_id"], 1, "{first}");
    let blocked = call(&mut ws, "step", step.clone()).await;
    assert_eq!(blocked["reason"], "visual_inspection_required");
    call(&mut ws, "panorama", json!({"tilt_deg":-20})).await;
    assert_eq!(
        call(&mut ws, "step", step.clone()).await["reason"],
        "visual_obstacle"
    );
    let turn = call(&mut ws, "step", json!({"kind":"pivot","angle_deg":90})).await;
    assert_eq!(turn["step_id"], 2);
    assert_eq!(
        call(&mut ws, "step", step.clone()).await["reason"],
        "visual_inspection_required"
    );
    call(&mut ws, "panorama", json!({"tilt_deg":-20})).await;
    let moved = call(&mut ws, "step", step).await;
    assert_eq!(moved["step_id"], 3, "{moved}");
}

#[tokio::test]
async fn observed_edges_block_later_segments_and_survive_unrelated_looks_and_pins() {
    let mut ws = parked_sim();
    let map = call(&mut ws, "get_map_image", json!({})).await;
    let nav = json!({"id":"A","revision":map["space"]["revision"]});
    assert_eq!(
        call(&mut ws, "navigate_to_viewpoint", nav.clone()).await["reason"],
        "visual_inspection_required"
    );
    let pano = call(&mut ws, "panorama", json!({})).await;
    let blocked = call(
        &mut ws,
        "move_path",
        json!({"waypoints":[
        {"dx_m":0.12,"dy_m":0.05},{"dx_m":0.8,"dy_m":0.05}]}),
    )
    .await;
    assert_eq!(blocked["reason"], "visual_obstacle", "{blocked}");
    assert_eq!(blocked["observed_frame_id"], pano["frames"][1]["frame_id"]);
    call(&mut ws, "look", json!({"pan_deg":-90,"tilt_deg":-20})).await;
    let unrelated = json!({"name":"other","low_obstacle":true,"x_m":1.,"y_m":1.,"radius_m":0.06});
    assert_eq!(
        call(&mut ws, "record_landmark", unrelated).await["ok"],
        true
    );
    let offered = call(&mut ws, "get_map_image", json!({})).await;
    let candidate = &offered["space"]["viewpoints"][0];
    assert_eq!(candidate["id"], "A");
    assert_eq!(candidate["route_available"], false);
    assert_eq!(candidate["visual_check"]["reason"], "visual_obstacle");
    let blocked = call(
        &mut ws,
        "navigate_to_viewpoint",
        json!({"id":"A","revision":offered["space"]["revision"]}),
    )
    .await;
    assert_eq!(blocked, candidate["visual_check"]);
    let sim = ws.sim.as_ref().unwrap();
    assert_eq!(sim.pose, MapPose::default());
    assert_eq!(sim.steps_executed, 0);
    assert_eq!(sim.trail.len(), 1);
    assert_eq!(sim.revision, 2);
}

#[tokio::test]
async fn hidden_side_needs_a_measured_footprint_even_with_clear_waypoints() {
    let mut ws = parked_sim();
    let pano = call(
        &mut ws,
        "panorama",
        json!({"angles_deg":[0,60,90],"tilt_deg":-20}),
    )
    .await;
    // This path misses the front edge by 29.5 cm. Its last segment would
    // hit the hidden back of the box. An arbitrary tiny pin is insufficient.
    let path = json!({"waypoints":[{"dx_m":0.18,"dy_m":0.5},
        {"dx_m":0.72,"dy_m":0.5},{"dx_m":0.72,"dy_m":0.0}]});
    let occluded = call(&mut ws, "move_path", path.clone()).await;
    assert_eq!(occluded["reason"], "visual_occlusion", "{occluded}");
    let safe = json!({"waypoints":[{"dx_m":0.18,"dy_m":0.5},
        {"dx_m":0.87,"dy_m":0.5},{"dx_m":1.05,"dy_m":0.0}]});
    let pin = json!({"name":"guess","x_m":0.,"y_m":0.52,"radius_m":0.05,"low_obstacle":true});
    call(&mut ws, "record_landmark", pin).await;
    assert_eq!(
        call(&mut ws, "move_path", safe.clone()).await["reason"],
        "visual_occlusion"
    );
    let candidate = pano["frames"][0]["floor_edges_px"][0].clone();
    assert_eq!(candidate["frame_id"], pano["frames"][0]["frame_id"]);
    let estimate = call(&mut ws, "locate_object", candidate).await;
    assert_eq!(estimate["ok"], true, "{estimate}");
    assert_eq!(
        call(&mut ws, "move_path", safe.clone()).await["reason"],
        "visual_occlusion"
    );
    let mut pin = estimate["suggested_pin"].clone();
    pin["name"] = json!("measured box");
    assert_eq!(call(&mut ws, "record_landmark", pin).await["ok"], true);
    assert_eq!(
        call(&mut ws, "move_path", path).await["reason"],
        "obstacle_veto"
    );
    let movement = call(&mut ws, "move_path", safe).await;
    assert_eq!(movement["step_id"], 1, "{movement}");
}

#[tokio::test]
async fn goto_tracks_replan_handoff_and_dry_run_preview_without_spurious_stop() {
    let plan = json!({
        "goal_world": [0.0, 0.75],
        "move_spec": "path:+0.30,+0.00;+0.75,+0.00",
        "total_length_m": 0.75,
        "min_clearance_m": 0.25,
        "truncated": false
    });
    let (mut ws, server) = fixture(vec![
        // 1. Read-only dry_run preview works without fetching motion-arm status.
        reply(
            "POST /goto",
            json!({"ok":true,"dry_run":true,"move":"path:+0.30,+0.00;+0.75,+0.00","plan":plan}),
        ),
        // 2. Explicit 409 from POST /goto returns structured veto without sending /stop.
        status(),
        Reply {
            status: 409,
            ..reply("POST /goto", json!({"error":"goal unreachable"}))
        },
        // 3. Live POST /goto -> step 11 vetoes and hands off to replan step 12 -> step 12 succeeds!
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /goto",
                json!({"ok":true,"step_id":11,"move":"path:+0.30,+0.00;+0.75,+0.00","plan":plan}),
            )
        },
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":11,"last_step":{"step_id":10,"stop_reason":"target_reached","settled_at_rest":true}}),
        ),
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":12,"last_step":{
                "step_id":11,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":12,"replaced_by_move":"path:+0.10,+0.30;+0.75,+0.00"
            }}),
        ),
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":12,"move_spec":"path:+0.10,+0.30;+0.75,+0.00",
                "stop_reason":"target_reached","settled_at_rest":true,
                "travel_cm":92.4,"gyro_deg":2.1,"duration_ms":4200,"nudge_ticks":3
            }}),
        ),
    ])
    .await;

    // Preview works even while disarmed.
    ws.allow_motion = false;
    let preview = call(
        &mut ws,
        "goto",
        json!({"x_m":0.0,"y_m":0.75,"dry_run":true}),
    )
    .await;
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["plan"]["min_clearance_m"], 0.25);

    // Live execution refuses while disarmed before touching the network.
    let disarmed = call(&mut ws, "goto", json!({"x_m":0.0,"y_m":0.75})).await;
    assert_eq!(disarmed["reason"], "motion_disabled");

    ws.allow_motion = true;
    let refused = call(&mut ws, "goto", json!({"x_m":0.0,"y_m":3.5})).await;
    assert_eq!(refused["vetoed"], true);
    assert_eq!(refused["reason"], "supervisor_rejected");
    assert!(!ws.motion_dispatched);

    let arrived = call(&mut ws, "goto", json!({"x_m":0.0,"y_m":0.75})).await;
    assert_eq!(arrived["ok"], true, "{arrived}");
    assert_eq!(arrived["step_id"], 12);
    assert_eq!(arrived["initial_step_id"], 11);
    assert_eq!(arrived["replanned"], true);
    assert_eq!(arrived["destination_reached"], false);
    assert_eq!(arrived["nudge_ticks"], 3);
    assert!(arrived.get("plan").is_none());
    assert_eq!(arrived["initial_plan"]["min_clearance_m"], 0.25);
    assert!(!ws.motion_dispatched);

    let bodies = server.await.unwrap();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["dry_run"], true);
    assert_eq!(bodies[2]["replan_on_veto"], true);
}

#[tokio::test]
async fn orbit_landmark_and_vitals_queue_telemetry_match_moused_contract() {
    let (mut ws, server) = fixture(vec![
        reply(
            "POST /orbit",
            json!({"ok":true,"dry_run":true,"move":"path:+0.10,+0.20;+0.30,+0.20","plan":{"total_length_m":1.84,"min_clearance_m":0.22}}),
        ),
        status(),
        Reply {
            status: 409,
            ..reply("POST /orbit", json!({"error":"full 360-deg orbit at radius 0.45 m exceeds single-step path limits"}))
        },
        status(),
        Reply {
            status: 202,
            ..reply("POST /orbit", json!({"ok":true,"step_id":20,"move":"path:+0.10,+0.20;+0.30,+0.20"}))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":20,"move_spec":"path:+0.10,+0.20;+0.30,+0.20",
                "stop_reason":"target_reached","settled_at_rest":true,
                "travel_cm":184.0,"gyro_deg":359.0,"duration_ms":9100,"path_splices":1
            }}),
        ),
        reply(
            "GET /status",
            json!({
                "power": {
                    "v_volts": 11.95, "level": "ok", "state": "discharging",
                    "tether_state": "disconnected", "tether_source": "gpio_switch",
                    "soc_pct": 78.5, "remaining_wh": 21.6, "remaining_minutes": 182.0,
                    "soc_calibrated": true
                },
                "esp32": {"power_w": 5.4, "current_a": 0.45, "fw": 6, "ina219_overflow": false},
                "motion": {
                    "motion_enabled": true, "mode": "step", "active_step_id": 21,
                    "active_move": "path:4(+0.20,+0.00;+0.40,+0.10)",
                    "path_waypoints_remaining": 3, "path_waypoints_total": 4,
                    "path_active_segment": 1, "path_remaining_m": 0.85,
                    "path_splices": 2, "path_lease_remaining_ms": 3400,
                    "gimbal": {"pan_deg": 0.0, "tilt_deg": 0.0},
                    "lidar": {"forward_clearance_m": 1.1, "forward_coverage_ok": true, "reflex_veto": false}
                }
            }),
        ),
        reply(
            "GET /status",
            json!({
                "motion": {
                    "mode": "step", "active_step_id": 21, "active_move": "path:4(+0.20,+0.00;+0.40,+0.10)",
                    "path_waypoints_remaining": 3, "path_waypoints_total": 4,
                    "path_active_segment": 1, "path_remaining_m": 0.85,
                    "path_splices": 2, "path_lease_remaining_ms": 3400,
                    "gimbal": {"pan_deg": 0.0, "tilt_deg": 0.0},
                    "lidar": {"forward_clearance_m": 1.1, "forward_coverage_ok": true, "reflex_veto": false},
                    "last_step": {
                        "step_id": 20, "move_spec": "path:8(...)", "stop_reason": "target_reached",
                        "settled_at_rest": true, "travel_cm": 184.0, "gyro_deg": 359.0,
                        "nudge_ticks": 2, "path_splices": 1
                    }
                },
                "last_telemetry": {"odl_cm": 100.0, "odr_cm": 100.0},
                "esp32": {"ticks_l": 1000, "ticks_r": 1000}
            }),
        ),
    ])
    .await;

    let preview = call(
        &mut ws,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.30,"dry_run":true}),
    )
    .await;
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["dry_run"], true);

    let oversized = call(
        &mut ws,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.45}),
    )
    .await;
    assert_eq!(oversized["reason"], "supervisor_rejected");

    let orbited = call(
        &mut ws,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.30,"clockwise":false}),
    )
    .await;
    assert_eq!(orbited["ok"], true, "{orbited}");
    assert_eq!(orbited["step_id"], 20);
    assert_eq!(orbited["path_splices"], 1);

    let vitals = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(vitals["soc_pct"], 78.5);
    assert_eq!(vitals["remaining_minutes"], 182.0);
    assert_eq!(vitals["esp32_fw"], 6);
    assert_eq!(vitals["ina219_overflow"], false);

    let map_state = call(&mut ws, "get_map_state", json!({})).await;
    assert_eq!(map_state["path_waypoints_remaining"], 3);
    assert_eq!(map_state["path_splices"], 2);
    assert_eq!(map_state["path_lease_remaining_ms"], 3400);
    assert_eq!(map_state["last_step"]["nudge_ticks"], 2);

    let bodies = server.await.unwrap();
    assert_eq!(bodies[2]["clockwise"], false);
}

#[tokio::test]
async fn simulated_goto_and_orbit_enforce_tether_inspection_and_single_step_orbit_cap() {
    let mut ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig::default()),
        true,
        "unused".into(),
    )
    .unwrap();
    // Dry-run goto works even while tethered, and reports visual_check.
    let preview = call(
        &mut ws,
        "goto",
        json!({"dx_m":0.20,"dy_m":0.35,"dry_run":true}),
    )
    .await;
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(
        preview["visual_check"]["reason"],
        "visual_inspection_required"
    );
    // Live goto is strictly vetoed while tethered.
    let tethered = call(&mut ws, "goto", json!({"dx_m":0.20,"dy_m":0.35})).await;
    assert_eq!(tethered["reason"], "tether_not_disconnected");

    // Unplug: goto still enforces visual inspection before moving.
    ws.sim.as_mut().unwrap().charging = false;
    ws.sim.as_mut().unwrap().tether_state = "disconnected".into();
    let needs_look = call(&mut ws, "goto", json!({"dx_m":0.20,"dy_m":0.35})).await;
    assert_eq!(needs_look["reason"], "visual_inspection_required");

    // Pin a bottle in open forward-right scanned floor and verify oversized 45 cm orbit is
    // rejected while 32 cm dry-run succeeds.
    assert_eq!(
        call(
            &mut ws,
            "record_landmark",
            json!({"name":"bottle","x_m":0.45,"y_m":0.35,"radius_m":0.04,"low_obstacle":true}),
        )
        .await["ok"],
        true
    );
    let oversized = call(
        &mut ws,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.45,"dry_run":true}),
    )
    .await;
    assert_eq!(oversized["vetoed"], true, "{oversized}");
    assert_eq!(oversized["reason"], "orbit_unavailable");

    let valid_orbit = call(
        &mut ws,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.32,"dry_run":true}),
    )
    .await;
    assert_eq!(valid_orbit["ok"], true, "{valid_orbit}");
    assert_eq!(valid_orbit["dry_run"], true);

    // N1: Default simulated goto standoff stays safely outside keep-out radius.
    let approach = call(&mut ws, "goto", json!({"landmark":"bottle","dry_run":true})).await;
    assert_eq!(
        approach["ok"], true,
        "default landmark standoff should plan cleanly outside keep-out: {approach}"
    );

    // B4: Large landmark (> 7.85 cm radius -> min_safe_r > 0.36 m) with default radius and
    // extreme finite coordinates both return clean orbit_unavailable without panicking.
    assert_eq!(
        call(
            &mut ws,
            "record_landmark",
            json!({"name":"wide_box","x_m":0.45,"y_m":0.80,"radius_m":0.10,"low_obstacle":true}),
        )
        .await["ok"],
        true
    );
    let large_default = call(
        &mut ws,
        "orbit_landmark",
        json!({"landmark":"wide_box","dry_run":true}),
    )
    .await;
    assert_eq!(large_default["vetoed"], true, "{large_default}");
    assert_eq!(large_default["reason"], "orbit_unavailable");

    let huge_coords = call(
        &mut ws,
        "orbit_landmark",
        json!({"x_m":1.0e10,"y_m":0.0,"radius_m":0.32,"dry_run":true}),
    )
    .await;
    assert_eq!(huge_coords["vetoed"], true, "{huge_coords}");
    assert_eq!(huge_coords["reason"], "orbit_unavailable");

    // B3 / N6: Malformed optional boolean strings AND explicit JSON null are rejected before dispatch.
    for bad_val in [json!("true"), Value::Null] {
        let bad_bool = call(
            &mut ws,
            "goto",
            json!({"dx_m":0.20,"dy_m":0.35,"dry_run":bad_val}),
        )
        .await;
        assert_eq!(bad_bool["ok"], false, "{bad_bool}");
        assert!(
            bad_bool["error"]
                .as_str()
                .unwrap_or("")
                .contains("dry_run must be a boolean"),
            "{bad_bool}"
        );
    }

    // N4: When rover is within 5 cm of ring[0], preview validates actual pose -> ring[1] chord.
    let mut chord_ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..SimMouseConfig::default()
        }),
        true,
        "unused".into(),
    )
    .unwrap();
    let _ = call(
        &mut chord_ws,
        "step",
        json!({"kind":"pivot","angle_deg":90.0}),
    )
    .await;
    let _ = call(
        &mut chord_ws,
        "step",
        json!({"kind":"pivot","angle_deg":-90.0}),
    )
    .await;
    assert_eq!(
        call(
            &mut chord_ws,
            "record_landmark",
            json!({"name":"pin","x_m":0.1824,"y_m":0.2432,"radius_m":0.04,"low_obstacle":true}),
        )
        .await["ok"],
        true
    );
    let chord_preview = call(
        &mut chord_ws,
        "orbit_landmark",
        json!({"landmark":"pin","radius_m":0.32,"dry_run":true}),
    )
    .await;
    assert_eq!(
        chord_preview["reason"], "orbit_unavailable",
        "preview must reject obstructed entry-omitted chord: {chord_preview}"
    );
}

#[tokio::test]
async fn rejected_409_with_truncated_or_stalled_body_never_triggers_stop() {
    for (tool, route, args) in [
        ("goto", "POST /goto", json!({"x_m":0.2,"y_m":0.6})),
        (
            "orbit_landmark",
            "POST /orbit",
            json!({"landmark":"bottle","radius_m":0.32}),
        ),
    ] {
        for mode in ["truncated", "stalled"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen_srv = seen.clone();
            let server = tokio::spawn(async move {
                // Accept GET /status, POST <route>, and fail if an unexpected POST /stop arrives.
                for idx in 0..2 {
                    let (stream, _) =
                        tokio::time::timeout(Duration::from_secs(4), listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut req_line = String::new();
                    reader.read_line(&mut req_line).await.unwrap();
                    let head = req_line.trim_end().to_owned();
                    seen_srv.lock().unwrap().push(head.clone());
                    let mut len = 0usize;
                    loop {
                        let mut h = String::new();
                        assert!(reader.read_line(&mut h).await.unwrap() > 0);
                        if h == "\r\n" {
                            break;
                        }
                        if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0u8; len];
                    reader.read_exact(&mut body).await.unwrap();
                    if idx == 0 {
                        let status_body = status().bytes;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            status_body.len()
                        );
                        reader.write_all(hdr.as_bytes()).await.unwrap();
                        reader.write_all(&status_body).await.unwrap();
                    } else if mode == "truncated" {
                        // Advertise 120 bytes but close immediately after 12 bytes.
                        let hdr = "HTTP/1.1 409 Conflict\r\nContent-Length: 120\r\nConnection: close\r\n\r\n{\"error\":\"tr";
                        reader.write_all(hdr.as_bytes()).await.unwrap();
                        let _ = reader.shutdown().await;
                    } else {
                        // Advertise 120 bytes and stall beyond the 250 ms bounded read window.
                        let hdr = "HTTP/1.1 409 Conflict\r\nContent-Length: 120\r\nConnection: close\r\n\r\n{\"error\":\"st";
                        reader.write_all(hdr.as_bytes()).await.unwrap();
                        let _ = reader.flush().await;
                        tokio::time::sleep(Duration::from_millis(450)).await;
                    }
                }
                // Brief wait to ensure no unexpected POST /stop arrives.
                if let Ok(Ok((stream, _))) =
                    tokio::time::timeout(Duration::from_millis(120), listener.accept()).await
                {
                    let mut reader = BufReader::new(stream);
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line).await;
                    seen_srv
                        .lock()
                        .unwrap()
                        .push(req_line.trim_end().to_owned());
                }
            });

            let mut ws =
                MouseWorkspace::open(MouseTarget::Live { base_url }, true, "unused".into())
                    .unwrap();
            let res = call(&mut ws, tool, args.clone()).await;
            assert_eq!(res["vetoed"], true, "{tool} ({mode}): {res}");
            assert_eq!(
                res["reason"], "supervisor_rejected",
                "{tool} ({mode}): {res}"
            );
            assert_eq!(res["status"], 409, "{tool} ({mode}): {res}");
            assert!(
                !ws.motion_dispatched,
                "{tool} ({mode}) must clear motion_dispatched"
            );
            server.await.unwrap();
            let log = seen.lock().unwrap().clone();
            assert_eq!(
                log.len(),
                2,
                "{tool} ({mode}) must never send /stop: {log:?}"
            );
            assert_eq!(log[0], "GET /status HTTP/1.1");
            assert_eq!(log[1], format!("{route} HTTP/1.1"));
        }
    }
}

#[tokio::test]
async fn contradictory_replan_handoffs_dry_run_motion_and_truncated_arrival_are_handled_safely() {
    // 1. Step 11 names replacement 12 while unrelated step 99 is active -> error, NO /stop!
    let (mut ws1, srv1) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":11}))
        },
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":99,"last_step":{
                "step_id":11,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":12
            }}),
        ),
    ])
    .await;
    let r1 = call(&mut ws1, "goto", json!({"x_m":0.1,"y_m":0.6})).await;
    assert_eq!(r1["ok"], false, "{r1}");
    assert!(
        !ws1.motion_dispatched,
        "must not claim ownership of step 99"
    );
    srv1.await.unwrap();

    // 2. replan_on_veto:false reports replacement 12 active -> protocol error + bounded /stop!
    let (mut ws2, srv2) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":11}))
        },
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":12,"last_step":{
                "step_id":11,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":12
            }}),
        ),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    let r2 = call(
        &mut ws2,
        "goto",
        json!({"x_m":0.1,"y_m":0.6,"replan_on_veto":false}),
    )
    .await;
    assert_eq!(r2["ok"], false, "{r2}");
    assert!(!ws2.motion_dispatched);
    srv2.await.unwrap();

    // 3. Replacement chain 11 -> 12 -> 13 with 13 active -> error + bounded /stop!
    let (mut ws3, srv3) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":11}))
        },
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":12,"last_step":{
                "step_id":11,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":12
            }}),
        ),
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":13,"last_step":{
                "step_id":12,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":13
            }}),
        ),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    let r3 = call(&mut ws3, "goto", json!({"x_m":0.1,"y_m":0.6})).await;
    assert_eq!(r3["ok"], false, "{r3}");
    assert!(!ws3.motion_dispatched);
    srv3.await.unwrap();

    // 4. Malformed replaced_by_step_id while mode=="step" -> error + bounded /stop!
    let (mut ws4, srv4) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":11}))
        },
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":12,"last_step":{
                "step_id":11,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":"twelve"
            }}),
        ),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    let r4 = call(&mut ws4, "goto", json!({"x_m":0.1,"y_m":0.6})).await;
    assert_eq!(r4["ok"], false, "{r4}");
    assert!(!ws4.motion_dispatched);
    srv4.await.unwrap();

    // 5. B3: Disarmed live dry_run that unexpectedly receives a live step_id triggers /stop!
    let (mut ws5, srv5) = fixture(vec![
        reply(
            "POST /orbit",
            json!({"ok":true,"step_id":11,"plan":{"truncated":false}}),
        ),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    ws5.allow_motion = false;
    let r5 = call(
        &mut ws5,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.32,"dry_run":true}),
    )
    .await;
    assert_eq!(r5["ok"], false, "{r5}");
    assert!(!ws5.motion_dispatched);
    srv5.await.unwrap();

    // 6. N5 / N5.1: Truncated, spliced, or malformed-truncated plans never claim destination_reached=true.
    let (mut ws6, srv6) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /goto",
                json!({"ok":true,"step_id":25,"move":"path:8(...)","plan":{"total_length_m":2.35,"truncated":true}}),
            )
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":25,"move_spec":"path:8(...)","stop_reason":"target_reached",
                "settled_at_rest":true,"travel_cm":235.0,"gyro_deg":0.0,"duration_ms":9000
            }}),
        ),
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /goto",
                json!({"ok":true,"step_id":26,"move":"path:2(+0.3,+0.0;+0.6,+0.0)","plan":{"total_length_m":0.6,"truncated":false}}),
            )
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":26,"move_spec":"path:2(+0.3,+0.0;+0.4,+0.3)","stop_reason":"target_reached",
                "settled_at_rest":true,"travel_cm":70.0,"gyro_deg":30.0,"duration_ms":4000,"path_splices":1
            }}),
        ),
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /goto",
                json!({"ok":true,"step_id":27,"move":"path:1(+0.4,+0.0)","plan":{"total_length_m":0.4,"truncated":"true"}}),
            )
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":27,"move_spec":"path:1(+0.4,+0.0)","stop_reason":"target_reached",
                "settled_at_rest":true,"travel_cm":40.0,"gyro_deg":0.0,"duration_ms":2000
            }}),
        ),
    ])
    .await;
    let r6 = call(&mut ws6, "goto", json!({"x_m":0.0,"y_m":3.2})).await;
    assert_eq!(r6["ok"], true, "{r6}");
    assert_eq!(r6["partial_segment"], true);
    assert_eq!(r6["destination_reached"], false);
    assert_eq!(r6["plan"]["truncated"], true);

    let r6_spliced = call(&mut ws6, "goto", json!({"x_m":0.0,"y_m":0.6})).await;
    assert_eq!(r6_spliced["ok"], true, "{r6_spliced}");
    assert_eq!(r6_spliced["destination_reached"], false);
    assert!(r6_spliced.get("plan").is_none());
    assert_eq!(r6_spliced["initial_plan"]["truncated"], false);

    let r6_malformed = call(&mut ws6, "goto", json!({"x_m":0.0,"y_m":0.4})).await;
    assert_eq!(r6_malformed["ok"], true, "{r6_malformed}");
    assert_eq!(r6_malformed["destination_reached"], false);
    srv6.await.unwrap();

    // 7. B2.1: Contradictory mode/active_step_id snapshots trigger /stop instead of succeeding.
    let (mut ws7, srv7) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":30}))
        },
        // Contradiction A: mode="idle" alongside active_step_id=31 on replan handoff.
        reply(
            "GET /motion",
            json!({"mode":"idle","active_step_id":31,"last_step":{
                "step_id":30,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":31
            }}),
        ),
        reply("POST /stop", json!({"ok":true})),
        // Contradiction B: active_step_id=32 simultaneously with completed last_step=32.
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":32}))
        },
        reply(
            "GET /motion",
            json!({"mode":"step","active_step_id":32,"last_step":{
                "step_id":32,"stop_reason":"target_reached","settled_at_rest":true
            }}),
        ),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    let r7a = call(&mut ws7, "goto", json!({"x_m":0.1,"y_m":0.6})).await;
    assert_eq!(r7a["ok"], false, "{r7a}");
    assert!(!ws7.motion_dispatched);
    let r7b = call(&mut ws7, "goto", json!({"x_m":0.1,"y_m":0.6})).await;
    assert_eq!(r7b["ok"], false, "{r7b}");
    assert!(!ws7.motion_dispatched);
    srv7.await.unwrap();

    // 8. B2.2: Missed handoff followed by independent manual `/drive` (mode="drive", no active_step_id)
    // must NOT send `/stop`!
    let (mut ws8, srv8) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":40}))
        },
        reply(
            "GET /motion",
            json!({"mode":"drive","last_step":{
                "step_id":41,"stop_reason":"target_reached","settled_at_rest":true
            }}),
        ),
    ])
    .await;
    let r8 = call(&mut ws8, "goto", json!({"x_m":0.1,"y_m":0.6})).await;
    assert_eq!(r8["ok"], false, "{r8}");
    assert!(
        !ws8.motion_dispatched,
        "manual drive belongs to another driver"
    );
    srv8.await.unwrap();

    // 9. B3.1: HTTP 202 on dry_run with truncated body OR spoofed vetoed=true triggers /stop!
    let (mut ws9, srv9) = fixture(vec![
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"vetoed":true,"step_id":50}))
        },
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    ws9.allow_motion = false;
    let r9 = call(
        &mut ws9,
        "goto",
        json!({"x_m":0.1,"y_m":0.5,"dry_run":true}),
    )
    .await;
    assert_eq!(r9["ok"], false, "{r9}");
    assert!(!ws9.motion_dispatched);
    srv9.await.unwrap();

    // Also test HTTP 202 with truncated body on disarmed dry_run -> still sends POST /stop!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let stop_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop_seen.clone();
    let trunc_srv = tokio::spawn(async move {
        for idx in 0..2 {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(4), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).await.unwrap();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                assert!(reader.read_line(&mut h).await.unwrap() > 0);
                if h == "\r\n" {
                    break;
                }
                if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).await.unwrap();
            if idx == 0 {
                assert_eq!(req_line.trim_end(), "POST /goto HTTP/1.1");
                let hdr = "HTTP/1.1 202 Accepted\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ok\":true,\"step";
                reader.write_all(hdr.as_bytes()).await.unwrap();
                let _ = reader.shutdown().await;
            } else {
                assert_eq!(req_line.trim_end(), "POST /stop HTTP/1.1");
                stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
                reader.write_all(resp.as_bytes()).await.unwrap();
            }
        }
    });
    let mut ws10 =
        MouseWorkspace::open(MouseTarget::Live { base_url }, false, "unused".into()).unwrap();
    let r10 = call(
        &mut ws10,
        "goto",
        json!({"x_m":0.1,"y_m":0.5,"dry_run":true}),
    )
    .await;
    assert_eq!(r10["ok"], false, "{r10}");
    assert!(!ws10.motion_dispatched);
    trunc_srv.await.unwrap();
    assert!(
        stop_seen.load(std::sync::atomic::Ordering::SeqCst),
        "truncated HTTP 202 preview must trigger emergency POST /stop"
    );

    // 10. B3.2: A rejected 409 dry_run preview must NOT clear an existing unresolved
    // `motion_dispatched` flag from an earlier failed move!
    let (mut ws11, srv11) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":60}))
        },
        Reply {
            status: 503,
            ..reply("GET /motion", json!({"error":"transient failure"}))
        },
        Reply {
            status: 503,
            ..reply("POST /stop", json!({"error":"stop failed once"}))
        },
        Reply {
            status: 409,
            ..reply("POST /orbit", json!({"error":"orbit blocked"}))
        },
        // Follow-up live step checks vitals and is vetoed as previous_motion_unconfirmed without
        // dispatching POST /step; then session cleanup retries POST /stop and succeeds.
        status(),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    let r11_fail = call(&mut ws11, "goto", json!({"x_m":0.1,"y_m":0.5})).await;
    assert_eq!(r11_fail["ok"], false, "{r11_fail}");
    assert!(
        ws11.motion_dispatched,
        "failed stop must leave motion_dispatched set"
    );
    let r11_preview = call(
        &mut ws11,
        "orbit_landmark",
        json!({"landmark":"bottle","radius_m":0.32,"dry_run":true}),
    )
    .await;
    assert_eq!(r11_preview["reason"], "supervisor_rejected");
    assert!(
        ws11.motion_dispatched,
        "rejected dry_run must preserve unresolved motion_dispatched"
    );
    let r11_next = call(&mut ws11, "step", json!({"kind":"pivot","angle_deg":20.0})).await;
    assert_eq!(r11_next["reason"], "previous_motion_unconfirmed");
    let residuals = ws11.cleanup(Instant::now() + Duration::from_secs(2)).await;
    assert!(
        residuals.is_empty(),
        "cleanup should retry /stop: {residuals:?}"
    );
    assert!(!ws11.motion_dispatched);
    srv11.await.unwrap();

    // 11. B2.3: Missing mode (`{}` or omitted `mode` on handoff) retains cleanup -> sends `/stop`!
    let (mut ws12, srv12) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":70}))
        },
        reply("GET /motion", json!({})),
        reply("POST /stop", json!({"ok":true})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":71}))
        },
        reply(
            "GET /motion",
            json!({"active_step_id":72,"last_step":{
                "step_id":71,"stop_reason":"obstacle_veto","settled_at_rest":true,
                "replaced_by_step_id":72
            }}),
        ),
        reply("POST /stop", json!({"ok":true})),
    ])
    .await;
    assert_eq!(
        call(&mut ws12, "goto", json!({"x_m":0.1,"y_m":0.5})).await["ok"],
        false
    );
    assert_eq!(
        call(&mut ws12, "goto", json!({"x_m":0.1,"y_m":0.5})).await["ok"],
        false
    );
    srv12.await.unwrap();

    // 12. N5.2 / N5.3: Real moused multi-waypoint path format (`path:+0.39,...` vs `path:2(+0.39,...)`)
    // confirms destination_reached=true, while missing/contradictory route evidence or malformed
    // string path_splices returns destination_reached=false!
    let (mut ws13, srv13) = fixture(vec![
        // Real moused 2-waypoint goto: planner move_spec vs completion path:2(...)
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /goto",
                json!({
                    "ok": true, "step_id": 80,
                    "move": "path:+0.39,+0.01;+0.78,+0.03",
                    "plan": {"move_spec": "path:+0.39,+0.01;+0.78,+0.03", "truncated": false},
                    "status": {"mode": "step", "active_step_id": 80, "active_move": "path:2(+0.39,+0.01;+0.78,+0.03)"}
                }),
            )
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":80,"move_spec":"path:2(+0.39,+0.01;+0.78,+0.03)",
                "stop_reason":"target_reached","settled_at_rest":true,
                "travel_cm":78.0,"gyro_deg":2.0,"duration_ms":4500
            }}),
        ),
        // Missing move & plan.move_spec -> cannot confirm arrival
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":81,"plan":{"truncated":false}}))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":81,"move_spec":"waypoint:+0.40,+0.00",
                "stop_reason":"target_reached","settled_at_rest":true
            }}),
        ),
        // Contradictory move vs plan.move_spec -> cannot confirm arrival
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({
                "ok":true,"step_id":82,
                "move":"waypoint:+0.40,+0.00",
                "plan":{"move_spec":"waypoint:+0.55,+0.00","truncated":false}
            }))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":82,"move_spec":"waypoint:+0.40,+0.00",
                "stop_reason":"target_reached","settled_at_rest":true
            }}),
        ),
        // Malformed string path_splices:"1" -> cannot confirm arrival
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({
                "ok":true,"step_id":83,
                "move":"waypoint:+0.40,+0.00",
                "plan":{"move_spec":"waypoint:+0.40,+0.00","truncated":false}
            }))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{
                "step_id":83,"move_spec":"waypoint:+0.40,+0.00",
                "stop_reason":"target_reached","settled_at_rest":true,
                "path_splices":"1"
            }}),
        ),
        // N5.4 / Q4: Unknown spec, NaN waypoint, sub-cm mismatch, extreme float, and omitted
        // completion move_spec all report destination_reached=false and label `initial_plan`.
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":84,"move":"unknown","plan":{"move_spec":"unknown","truncated":false}}))
        },
        reply("GET /motion", json!({"mode":"idle","last_step":{"step_id":84,"move_spec":"unknown","stop_reason":"target_reached","settled_at_rest":true}})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":85,"move":"waypoint:NaN,+0.03","plan":{"move_spec":"waypoint:NaN,+0.03","truncated":false}}))
        },
        reply("GET /motion", json!({"mode":"idle","last_step":{"step_id":85,"move_spec":"waypoint:NaN,+0.03","stop_reason":"target_reached","settled_at_rest":true}})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":86,"move":"path:+0.39,+0.01;+0.78,+0.03","plan":{"move_spec":"path:+0.39,+0.01;+0.78,+0.03","truncated":false}}))
        },
        reply("GET /motion", json!({"mode":"idle","last_step":{"step_id":86,"move_spec":"path:2(+0.39,+0.01;+0.784,+0.03)","stop_reason":"target_reached","settled_at_rest":true}})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":87,"move":"path:+1e120,+0.00","plan":{"move_spec":"path:+1e120,+0.00","truncated":false}}))
        },
        reply("GET /motion", json!({"mode":"idle","last_step":{"step_id":87,"move_spec":"path:1(+2e120,+0.00)","stop_reason":"target_reached","settled_at_rest":true}})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /goto", json!({"ok":true,"step_id":88,"move":"waypoint:+0.40,+0.00","plan":{"move_spec":"waypoint:+0.40,+0.00","truncated":false}}))
        },
        reply("GET /motion", json!({"mode":"idle","last_step":{"step_id":88,"stop_reason":"target_reached","settled_at_rest":true}})),
    ])
    .await;
    let r13_real = call(&mut ws13, "goto", json!({"x_m":0.03,"y_m":0.78})).await;
    assert_eq!(r13_real["ok"], true, "{r13_real}");
    assert_eq!(r13_real["destination_reached"], true, "{r13_real}");
    assert!(r13_real.get("plan").is_some(), "{r13_real}");

    let r13_missing = call(&mut ws13, "goto", json!({"x_m":0.0,"y_m":0.4})).await;
    assert_eq!(r13_missing["ok"], true, "{r13_missing}");
    assert_eq!(r13_missing["destination_reached"], false, "{r13_missing}");
    assert!(r13_missing.get("initial_plan").is_some(), "{r13_missing}");

    let r13_conflict = call(&mut ws13, "goto", json!({"x_m":0.0,"y_m":0.4})).await;
    assert_eq!(r13_conflict["ok"], true, "{r13_conflict}");
    assert_eq!(r13_conflict["destination_reached"], false, "{r13_conflict}");
    assert!(r13_conflict.get("initial_plan").is_some(), "{r13_conflict}");

    let r13_bad_splice = call(&mut ws13, "goto", json!({"x_m":0.0,"y_m":0.4})).await;
    assert_eq!(r13_bad_splice["ok"], true, "{r13_bad_splice}");
    assert_eq!(
        r13_bad_splice["destination_reached"], false,
        "{r13_bad_splice}"
    );
    assert!(
        r13_bad_splice.get("initial_plan").is_some(),
        "{r13_bad_splice}"
    );

    for label in [
        "unknown",
        "nan_waypoint",
        "sub_cm_mismatch",
        "huge_float",
        "missing_done_move",
    ] {
        let r = call(&mut ws13, "goto", json!({"x_m":0.0,"y_m":0.4})).await;
        assert_eq!(r["ok"], true, "{label}: {r}");
        assert_eq!(r["destination_reached"], false, "{label}: {r}");
        assert!(r.get("plan").is_none(), "{label}: {r}");
        assert!(r.get("initial_plan").is_some(), "{label}: {r}");
    }
    srv13.await.unwrap();
}

#[tokio::test]
async fn drive_around_enforces_gates_polls_roam_and_stops_on_ambiguous_completion() {
    let status = || {
        reply(
            "GET /status",
            json!({
                "power": {"v_volts": 11.7, "level": "ok", "state": "discharging", "tether_state": "disconnected", "tether_source": "operator"},
                "esp32": {"power_w": 5.5, "current_a": 0.48},
                "host": {"cpu_temp_c": 48.0},
                "hardware": {"camera": {"mount": "fixed", "projection_calibrated": false}, "sensor_rig": "centered", "encoder_wheels": ["front_left", "front_right"]},
                "motion": {"motion_enabled": true, "mode": "idle", "lidar": {"forward_clearance_m": 1.1, "forward_coverage_ok": true, "reflex_veto": false}, "roam": {"active": false, "elapsed_s": 0.0, "distance_m": 0.0, "speed_mps": 0.0, "escaping": false}}
            }),
        )
    };

    // 1. Disarmed live workspace vetoes before any HTTP call.
    let mut ws_off = MouseWorkspace::open(
        MouseTarget::Live {
            base_url: "http://127.0.0.1:1".into(),
        },
        false,
        "unused".into(),
    )
    .unwrap();
    let disarmed = call(&mut ws_off, "drive_around", json!({"duration_s": 15})).await;
    assert_eq!(disarmed["vetoed"], true);
    assert_eq!(disarmed["reason"], "motion_disabled");

    // 2. Live POST /roam: 202 -> active poll -> duration_complete; 200 immediate frontiers_complete;
    //    409 rejection clears dispatch without /stop; tether_blocked reports ok=false.
    let (mut ws, srv) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /roam",
                json!({
                    "ok": true,
                    "roam_id": 1,
                    "roam": {"active": true, "id": 1, "mode": "cruise", "elapsed_s": 0.0, "duration_s": 15.0, "distance_m": 0.0, "speed_mps": 0.16, "escaping": false}
                }),
            )
        },
        reply(
            "GET /motion",
            json!({
                "mode": "drive",
                "roam": {"active": true, "id": 1, "mode": "cruise", "elapsed_s": 4.5, "duration_s": 15.0, "distance_m": 0.68, "speed_mps": 0.16, "escaping": false}
            }),
        ),
        reply(
            "GET /motion",
            json!({
                "mode": "idle",
                "roam": {"active": false, "id": 1, "mode": "cruise", "elapsed_s": 15.0, "duration_s": 15.0, "distance_m": 2.15, "speed_mps": 0.16, "escaping": false, "last_stop_reason": "duration_complete"}
            }),
        ),
        // Immediate 200 completion in explore mode (no frontiers left).
        status(),
        reply(
            "POST /roam",
            json!({
                "ok": true,
                "roam_id": 2,
                "roam": {"active": false, "id": 2, "mode": "explore", "elapsed_s": 0.0, "duration_s": 20.0, "distance_m": 0.0, "speed_mps": 0.16, "escaping": false, "last_stop_reason": "frontiers_complete"},
                "status": {"mode": "idle"}
            }),
        ),
        // Explicit 409 rejection must NOT trigger global /stop.
        status(),
        Reply {
            status: 409,
            ..reply("POST /roam", json!({"error": "tether_state=connected"}))
        },
        // Interrupted roam reports ok=false with exact stop_reason.
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /roam",
                json!({
                    "ok": true,
                    "roam_id": 3,
                    "roam": {"active": true, "id": 3, "mode": "cruise", "elapsed_s": 0.0, "duration_s": 15.0, "distance_m": 0.0, "speed_mps": 0.16, "escaping": false}
                }),
            )
        },
        reply(
            "GET /motion",
            json!({
                "mode": "idle",
                "roam": {"active": false, "id": 3, "mode": "cruise", "elapsed_s": 2.1, "duration_s": 15.0, "distance_m": 0.30, "speed_mps": 0.16, "escaping": false, "last_stop_reason": "tether_blocked"}
            }),
        ),
    ])
    .await;

    let done = call(
        &mut ws,
        "drive_around",
        json!({"mode": "cruise", "duration_s": 15, "speed_mps": 0.16}),
    )
    .await;
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["roam_id"], 1, "{done}");
    assert_eq!(done["stop_reason"], "duration_complete", "{done}");
    assert_eq!(done["distance_m"], 2.15, "{done}");
    assert_eq!(done["settled"], true, "{done}");

    let exp = call(&mut ws, "drive_around", json!({"mode": "explore"})).await;
    assert_eq!(exp["ok"], true, "{exp}");
    assert_eq!(exp["stop_reason"], "frontiers_complete", "{exp}");

    let rej = call(&mut ws, "drive_around", json!({})).await;
    assert_eq!(rej["ok"], false, "{rej}");

    let halted = call(&mut ws, "drive_around", json!({"duration_s": 15})).await;
    assert_eq!(halted["ok"], false, "{halted}");
    assert_eq!(halted["stop_reason"], "tether_blocked", "{halted}");
    srv.await.unwrap();

    // 3. Ambiguous /motion snapshot after POST /roam triggers bounded POST /stop cleanup.
    let (mut ws_amb, srv_amb) = fixture(vec![
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /roam",
                json!({
                    "ok": true,
                    "roam_id": 9,
                    "roam": {"active": true, "id": 9, "mode": "cruise", "elapsed_s": 0.0, "duration_s": 10.0, "distance_m": 0.0, "speed_mps": 0.16, "escaping": false}
                }),
            )
        },
        reply(
            "GET /motion",
            json!({"mode": "weird_unknown", "roam": null}),
        ),
        reply("POST /stop", json!({"ok": true})),
    ])
    .await;
    let amb = call(&mut ws_amb, "drive_around", json!({"duration_s": 10})).await;
    assert_eq!(amb["ok"], false, "{amb}");
    srv_amb.await.unwrap();

    // 4. Simulated drive_around enforces visual inspection before moving, then cruises once clear.
    let mut sim_ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..SimMouseConfig::default()
        }),
        true,
        "unused".into(),
    )
    .unwrap();
    let needs_look = call(&mut sim_ws, "drive_around", json!({"duration_s": 10})).await;
    assert_eq!(needs_look["ok"], false, "{needs_look}");
    assert_eq!(needs_look["vetoed"], true, "{needs_look}");
    assert_eq!(
        needs_look["reason"], "visual_inspection_required",
        "{needs_look}"
    );

    // Pivot to face the clear right corridor (+70 deg), inspect the floor, then drive_around moves safely.
    assert_eq!(
        call(
            &mut sim_ws,
            "step",
            json!({"kind": "pivot", "angle_deg": 70}),
        )
        .await["ok"],
        true
    );
    let _ = call(
        &mut sim_ws,
        "panorama",
        json!({"angles_deg": [-60, 0, 60], "tilt_deg": -20}),
    )
    .await;
    let _ = call(
        &mut sim_ws,
        "panorama",
        json!({"angles_deg": [-60, 0, 60], "tilt_deg": 0}),
    )
    .await;
    let sim_done = call(&mut sim_ws, "drive_around", json!({"duration_s": 15})).await;
    assert_eq!(sim_done["ok"], true, "{sim_done}");
    assert!(
        sim_done["distance_m"].as_f64().unwrap_or(0.0) > 0.1,
        "{sim_done}"
    );
}

#[tokio::test]
async fn get_vitals_reports_live_and_external_motion_across_checks() {
    let status_idle_1 = reply(
        "GET /status",
        json!({
            "uptime_s": 100.0,
            "clients": 2,
            "power": {"v_volts": 11.9, "level": "ok", "state": "discharging", "tether_state": "disconnected", "tether_source": "operator"},
            "esp32": {"power_w": 5.8, "current_a": 0.48, "ticks_l": 1000, "ticks_r": 1000},
            "last_telemetry": {"l_mps": 0.0, "r_mps": 0.0, "odl_cm": 50.0, "odr_cm": 50.0, "el_ticks": 1000, "er_ticks": 1000},
            "hardware": {"camera": {"mount": "fixed", "projection_calibrated": false}, "sensor_rig": "centered", "encoder_wheels": ["front_left", "front_right"]},
            "motion": {
                "mode": "idle",
                "motion_enabled": true,
                "cmd_left_mps": 0.0,
                "cmd_right_mps": 0.0,
                "lidar": {"forward_clearance_m": 0.72, "forward_coverage_ok": true, "reflex_veto": false},
                "last_step": {"step_id": 10, "move_spec": "forward:0.10", "stop_reason": "target_reached", "travel_cm": 10.0, "gyro_deg": 0.2, "duration_ms": 900, "settled_at_rest": true, "post_scan_hex": "deadbeef"}
            }
        }),
    );
    let status_moving = reply(
        "GET /status",
        json!({
            "uptime_s": 105.5,
            "clients": 2,
            "power": {"v_volts": 11.86, "level": "ok", "state": "discharging", "tether_state": "disconnected", "tether_source": "operator"},
            "esp32": {"power_w": 8.4, "current_a": 0.71, "ticks_l": 1240, "ticks_r": 1235},
            "last_telemetry": {"l_mps": 0.14, "r_mps": 0.14, "odl_cm": 53.0, "odr_cm": 52.9, "el_ticks": 1240, "er_ticks": 1235},
            "hardware": {"camera": {"mount": "fixed", "projection_calibrated": false}, "sensor_rig": "centered", "encoder_wheels": ["front_left", "front_right"]},
            "motion": {
                "mode": "step",
                "motion_enabled": true,
                "cmd_left_mps": 0.14,
                "cmd_right_mps": 0.14,
                "active_step_id": 11,
                "active_move": "forward:0.15",
                "lidar": {"forward_clearance_m": 0.58, "forward_coverage_ok": true, "reflex_veto": false},
                "last_step": {"step_id": 10, "move_spec": "forward:0.10", "stop_reason": "target_reached", "travel_cm": 10.0}
            }
        }),
    );
    let status_after_external_steps = reply(
        "GET /status",
        json!({
            "uptime_s": 120.0,
            "clients": 2,
            "power": {"v_volts": 11.84, "level": "ok", "state": "discharging", "tether_state": "disconnected", "tether_source": "operator"},
            "esp32": {"power_w": 5.9, "current_a": 0.50, "ticks_l": 1640, "ticks_r": 1590},
            "last_telemetry": {"l_mps": 0.0, "r_mps": 0.0, "odl_cm": 58.0, "odr_cm": 57.2, "el_ticks": 1640, "er_ticks": 1590},
            "hardware": {"camera": {"mount": "fixed", "projection_calibrated": false}, "sensor_rig": "centered", "encoder_wheels": ["front_left", "front_right"]},
            "motion": {
                "mode": "idle",
                "motion_enabled": true,
                "cmd_left_mps": 0.0,
                "cmd_right_mps": 0.0,
                "lidar": {"forward_clearance_m": 0.44, "forward_coverage_ok": true, "reflex_veto": false},
                "last_step": {"step_id": 13, "move_spec": "pivot:87", "stop_reason": "target_reached", "travel_cm": 19.4, "gyro_deg": 88.2}
            }
        }),
    );

    let (mut ws, server) = fixture(vec![
        status_idle_1,
        status_moving,
        status_after_external_steps,
    ])
    .await;
    ws.allow_motion = false;
    let tmp = std::env::temp_dir().join(format!(
        "mouse-vitals-motion-test-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    ws.notes_path = tmp.join("mouse-notes.md");

    let v1 = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(v1["moving_now"], false, "{v1}");
    assert!(v1["last_step"]["post_scan_hex"].is_null());
    assert_eq!(v1["last_step"]["step_id"], 10);
    assert_eq!(v1["connected_clients"], 2);
    assert!(v1.get("motion_since_last_check").is_none());

    let v2 = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(v2["moving_now"], true, "{v2}");
    assert_eq!(v2["active_move"], "forward:0.15");
    assert_eq!(v2["wheel_speed_mps"], json!({"left": 0.14, "right": 0.14}));
    assert_eq!(v2["motion_since_last_check"]["moved"], true);
    assert_eq!(
        v2["motion_since_last_check"]["delta_ticks"],
        json!({"left": 240, "right": 235})
    );

    let v3 = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(v3["moving_now"], false, "{v3}");
    assert_eq!(v3["motion_since_last_check"]["moved"], true, "{v3}");
    assert_eq!(v3["motion_since_last_check"]["new_steps"], 3);
    assert_eq!(v3["last_step"]["move_spec"], "pivot:87");
    assert!(
        v3["motion_since_last_check"]["note"]
            .as_str()
            .unwrap_or("")
            .contains("chat motion is disarmed"),
        "{v3}"
    );
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn get_vitals_exposes_rich_host_identity_acoustic_and_optional_terrain() {
    let rich_status = || {
        reply(
            "GET /status",
            json!({
                "uptime_s": 7200.4,
                "clients": 2,
                "power": {"v_volts": 11.82, "level": "ok", "state": "discharging", "tether_state": "disconnected", "tether_source": "operator"},
                "esp32": {"fw": 7, "power_w": 5.5, "current_a": 0.46, "ticks_l": 100, "ticks_r": 100},
                "hardware": {
                    "schema": "mouse.hardware.v1",
                    "sensor_rig": "centered",
                    "camera": {"mount": "fixed", "source": "rpicam", "projection_calibrated": false},
                    "encoder_wheels": ["front_left", "front_right"],
                    "lidar": {"height_mm": 150.0},
                    "microphone": "chassis_mic",
                    "front_depth": {"enabled": true, "calibration": "mouse_centered_v1", "mount": {"forward_mm": 95.0, "height_mm": 130.0}}
                },
                "host": {
                    "cpu_cores": 4,
                    "cpu_freq_mhz": 1500.0,
                    "cpu_governor": "schedutil",
                    "cpu_temp_c": 46.85,
                    "cpu_usage_ratio": 0.052,
                    "load1": 0.42, "load5": 0.31, "load15": 0.18,
                    "mem_used_bytes": 262_144_000, "mem_total_bytes": 4_294_967_296u64, "mem_used_ratio": 0.061,
                    "disk": {"used_bytes": 6_442_450_944u64, "available_bytes": 23_622_320_128u64, "total_bytes": 30_064_771_072u64, "used_ratio": 0.214},
                    "fan": {"rpm": 2100, "pwm_ratio": 0.35},
                    "pmic_power": {"ext5v_volts": 5.39, "total_watts": 1.83, "vdd_core_watts": 0.46, "wifi_watts": 0.21},
                    "ipv4": "192.168.1.99",
                    "wifi": [{"iface": "wlan0", "signal_dbm": -42.0, "link_quality": 68.0, "retries": 12}],
                    "net": [{"iface": "wlan0", "carrier": true, "rx_bytes": 10_485_760, "tx_bytes": 52_428_800, "rx_errors": 0, "tx_errors": 1}]
                },
                "acoustic": {
                    "state": "running", "sensor": "chassis_mic", "channels": 2, "sample_rate_hz": 48000, "age_ms": 14,
                    "baseline_ready": true, "baseline_rms_dbfs": -59.6, "clipped_frames_total": 3, "xruns_total": 0,
                    "latest": {"rms_dbfs": -58.2, "peak_hz": 140.6, "spectral_flux": 3.1, "clipped": false},
                    "delta": {"delta_rms_db": 1.4, "transient": false}
                },
                "motion": {
                    "mode": "idle", "motion_enabled": true,
                    "lidar": {"forward_clearance_m": 0.65, "forward_coverage_ok": true, "reflex_veto": false}
                }
            }),
        )
    };
    let terrain_reply = reply(
        "GET /terrain",
        json!({
            "schema": "mouse.terrain.v1",
            "summary": {"state": "observed", "age_ms": 15, "finding": "untrusted_tilt", "supported": 22, "low": 0, "raised": 4},
            "depth": {"raw_mm": [[4000, 4000, 4000, 4000, 4000, 4000, 4000, 4000], [240, 240, 240, 240, 240, 240, 240, 240]]}
        }),
    );

    let (mut ws, server) = fixture(vec![rich_status(), rich_status(), terrain_reply]).await;

    // 1. Default get_vitals {} fetches ONLY /status and returns identity, host, acoustic, front_depth.
    let v = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(v["identity"]["platform"], "Waveshare RaspRover 4WD");
    assert_eq!(v["identity"]["sbc"], "Raspberry Pi 5");
    assert_eq!(v["identity"]["front_depth"], "DFRobot VL53L7CX 8x8 ToF");
    assert_eq!(v["host"]["cpu_usage_pct"], 5.2);
    assert_eq!(v["host"]["ram_used_mib"], 250.0);
    assert_eq!(v["host"]["disk"]["used_pct"], 21.4);
    assert_eq!(v["host"]["fan"]["rpm"], 2100);
    assert_eq!(v["host"]["pmic"]["total_w"], 1.83);
    assert_eq!(v["host"]["wifi"]["signal_dbm"], -42.0);
    assert_eq!(v["host"]["wifi"]["rx_mib"], 10.0);
    assert!(
        v["host"].get("ipv4").is_none(),
        "private IPv4 must stay omitted"
    );
    assert_eq!(v["acoustic"]["rms_dbfs"], -58.2);
    assert_eq!(v["acoustic"]["peak_hz"], 140.6);
    assert_eq!(v["front_depth"]["enabled"], true);
    assert!(v.get("front_terrain").is_none());

    // 2. get_vitals {"include_terrain": true} also fetches /terrain and returns the 8x8 depth summary + raw_mm.
    let vt = call(&mut ws, "get_vitals", json!({"include_terrain": true})).await;
    assert_eq!(vt["front_terrain"]["ok"], true);
    assert_eq!(vt["front_terrain"]["supported"], 22);
    assert_eq!(vt["front_terrain"]["raised"], 4);
    assert_eq!(vt["front_terrain"]["raw_mm"][1][0], 240);
    assert!(server.await.unwrap().is_empty());
}

#[tokio::test]
async fn map_image_exposes_ordered_trail_route_recent_steps_and_persists_experience() {
    // Build a 60-point L-shaped live trail with headings so decimation + geometry are verified.
    let mut trail = Vec::new();
    for i in 0..30 {
        trail.push(json!({"x_m": 0.0, "y_m": (i as f64) * 0.04, "heading_deg": 0.0}));
    }
    for i in 1..=30 {
        trail.push(json!({"x_m": (i as f64) * 0.04, "y_m": 29.0 * 0.04, "heading_deg": 90.0}));
    }
    let status_with_history = || {
        reply(
            "GET /status",
            json!({
                "uptime_s": 400.0,
                "power": {"tether_state": "disconnected", "state": "discharging"},
                "hardware": {"camera_mount": "fixed"},
                "world": {"revision": 12, "pose": {"x_m": 1.2, "y_m": 1.16, "heading_deg": 90.0}, "trail_points": 60, "trail_saved_to_disk": false},
                "motion": {
                    "mode": "idle",
                    "motion_enabled": true,
                    "lidar": {"forward_clearance_m": 0.9, "forward_coverage_ok": true, "reflex_veto": false},
                    "last_step": {"step_id": 2, "move_spec": "forward:0.20", "stop_reason": "target_reached", "settled_at_rest": true, "travel_cm": 20.0, "gyro_deg": 0.5, "duration_ms": 900},
                    "recent_steps": [
                        {"step_id": 1, "move_spec": "pivot:90", "stop_reason": "target_reached", "settled_at_rest": true, "travel_cm": 18.0, "gyro_deg": 89.2, "duration_ms": 1100, "start_pose": {"x_m": 0.0, "y_m": 1.16, "heading_deg": 0.0}, "end_pose": {"x_m": 0.0, "y_m": 1.16, "heading_deg": 90.0}},
                        {"step_id": 2, "move_spec": "forward:0.20", "stop_reason": "target_reached", "settled_at_rest": true, "travel_cm": 20.0, "gyro_deg": 0.5, "duration_ms": 900, "start_pose": {"x_m": 0.0, "y_m": 1.16, "heading_deg": 90.0}, "end_pose": {"x_m": 0.2, "y_m": 1.16, "heading_deg": 90.0}}
                    ]
                }
            }),
        )
    };
    let map_reply = reply(
        "GET /map?cells=1",
        json!({
            "revision": 12,
            "pose": {"x_m": 1.2, "y_m": 1.16, "heading_deg": 90.0},
            "trail": trail,
            "trail_saved_to_disk": false,
            "grid": {"cols": 4, "rows": 4, "min_x_m": -1.0, "min_y_m": -1.0, "cell_m": 1.0, "cells": "................"},
            "landmarks": []
        }),
    );
    let views_reply = reply(
        "GET /viewpoints",
        json!({"revision": 12, "pose": {"x_m": 1.2, "y_m": 1.16, "heading_deg": 90.0}, "viewpoints": []}),
    );
    let sectors_reply = reply(
        "GET /lidar/sectors",
        json!({"scan_age_ms": 20, "sectors": []}),
    );

    let (mut ws, server) = fixture(vec![
        status_with_history(),
        status_with_history(),
        map_reply,
        views_reply,
        sectors_reply,
    ])
    .await;

    let state = call(&mut ws, "get_map_state", json!({})).await;
    assert_eq!(state["recent_steps"].as_array().unwrap().len(), 2);
    assert_eq!(state["recent_steps"][0]["move_spec"], "pivot:90");
    assert_eq!(state["recent_steps"][0]["end_pose"]["heading_deg"], 90.0);
    assert_eq!(state["world"]["trail_points"], 60);
    assert_eq!(state["world"]["trail_saved_to_disk"], false);

    let img = call(&mut ws, "get_map_image", json!({})).await;
    let ts = &img["space"]["trail_summary"];
    assert_eq!(ts["points"], 60);
    assert_eq!(ts["saved_to_disk"], false);
    assert_eq!(ts["decimated_from"], 60);
    assert!(ts["length_m"].as_f64().unwrap() > 2.3);
    assert!(ts["net_displacement_m"].as_f64().unwrap() > 1.6);
    let route = ts["route"].as_array().unwrap();
    assert!(
        route.len() <= 32 && route.len() >= 3,
        "L-turn should preserve start, corner, and end cleanly: {route:?}"
    );
    assert_eq!(route[0]["x_m"], 0.0);
    assert_eq!(route[0]["y_m"], 0.0);
    assert_eq!(route[0]["heading_deg"], 0.0);
    assert_eq!(route.last().unwrap()["x_m"], 1.2);
    assert_eq!(route.last().unwrap()["heading_deg"], 90.0);
    assert_eq!(img["body"]["recent_steps"].as_array().unwrap().len(), 2);
    assert!(server.await.unwrap().is_empty());

    // Experience persistence across MouseWorkspace::open invocations in the same session dir.
    let tmp = std::env::temp_dir().join(format!(
        "playtime-mouse-exp-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let notes = tmp.join("mouse-notes.md");
    {
        let mut sim1 = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                ..Default::default()
            }),
            true,
            notes.clone(),
        )
        .unwrap();
        let _ = call(&mut sim1, "step", json!({"kind": "pivot", "angle_deg": 45})).await;
        assert_eq!(sim1.recent.len(), 1);
    }
    {
        let sim2 = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                ..Default::default()
            }),
            true,
            notes,
        )
        .unwrap();
        assert_eq!(
            sim2.recent.len(),
            1,
            "experience must persist across turns in the same session"
        );
        assert_eq!(sim2.recent[0]["tool"], "step");
        assert_eq!(sim2.recent[0]["angle_deg"], 45);
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn goto_retrace_trail_previews_chunks_multi_leg_and_handles_landmark_kind_and_zones() {
    // 1. Build a 2.6 m L-shaped live trail requiring >= 3 bounded legs to return to (0, 0).
    let mut trail = Vec::new();
    for i in 0..=30 {
        trail.push(json!({"x_m": 0.0, "y_m": (i as f64) * 0.05, "heading_deg": 0.0}));
    }
    for i in 1..=22 {
        trail.push(json!({"x_m": (i as f64) * 0.05, "y_m": 1.50, "heading_deg": 90.0}));
    }
    let end_pose = json!({"x_m": 1.10, "y_m": 1.50, "heading_deg": 90.0});
    let map_reply = |pose: Value| {
        reply(
            "GET /map?cells=1",
            json!({
                "revision": 20,
                "pose": pose,
                "trail": trail,
                "grid": {"cols": 8, "rows": 8, "min_x_m": -1.0, "min_y_m": -1.0, "cell_m": 0.5, "cells": ".".repeat(64)},
                "landmarks": []
            }),
        )
    };
    let views_reply = |pose: Value| {
        reply(
            "GET /viewpoints",
            json!({"revision": 20, "pose": pose, "viewpoints": []}),
        )
    };

    // Dry-run preview of target="start" + custom landmark kind + live retrace with leg-2 obstacle veto.
    let mid_pose = json!({"x_m": 0.15, "y_m": 1.50, "heading_deg": 270.0});
    let veto_pose = json!({"x_m": 0.0, "y_m": 1.35, "heading_deg": 180.0});
    let (mut ws, server) = fixture(vec![
        // 1) goto {target: "start", dry_run: true}
        map_reply(end_pose.clone()),
        views_reply(end_pose.clone()),
        // 2) record_landmark with custom kind="plushie"
        map_reply(end_pose.clone()),
        views_reply(end_pose.clone()),
        reply("POST /landmarks", json!({"ok": true, "landmark": {"name": "green_totoro", "kind": "plushie"}})),
        // 3) live goto {target: "start"}: initial scene, leg 1 vitals+scene+path+motion+after_scene, leg 2 vitals+scene+path+veto+after_scene
        map_reply(end_pose.clone()),
        views_reply(end_pose.clone()),
        status(),
        map_reply(end_pose.clone()),
        views_reply(end_pose.clone()),
        reply("POST /path", json!({"ok": true, "step_id": 51})),
        reply("GET /motion", json!({"mode": "idle", "last_step": {"step_id": 51, "stop_reason": "target_reached", "settled_at_rest": true, "travel_cm": 95.0}})),
        map_reply(mid_pose.clone()),
        views_reply(mid_pose.clone()),
        status(),
        map_reply(mid_pose.clone()),
        views_reply(mid_pose.clone()),
        reply("POST /path", json!({"ok": true, "step_id": 52})),
        reply("GET /motion", json!({"mode": "idle", "last_step": {"step_id": 52, "stop_reason": "obstacle_veto", "settled_at_rest": true, "travel_cm": 15.0}})),
        map_reply(veto_pose.clone()),
        views_reply(veto_pose.clone()),
    ])
    .await;

    let preview = call(&mut ws, "goto", json!({"target": "start", "dry_run": true})).await;
    assert_eq!(preview["ok"], true, "{preview}");
    assert_eq!(preview["mode"], "trail_retrace");
    assert_eq!(preview["dry_run"], true);
    assert!(
        preview["legs_planned"].as_u64().unwrap() >= 3,
        "2.6m L-trail should split into >=3 bounded legs: {preview}"
    );
    assert_eq!(preview["plan"]["goal_world"], json!([0.0, 0.0]));

    let pin = call(
        &mut ws,
        "record_landmark",
        json!({"name": "green_totoro", "kind": "plushie", "bearing_deg": 0.0, "range_m": 0.6, "radius_m": 0.08, "low_obstacle": false}),
    )
    .await;
    assert_eq!(pin["ok"], true, "{pin}");

    let exec = call(&mut ws, "goto", json!({"target": "start"})).await;
    assert_eq!(exec["ok"], false, "{exec}");
    assert_eq!(exec["mode"], "trail_retrace");
    assert_eq!(exec["arrived"], false);
    assert_eq!(exec["legs_completed"], 1);
    assert_eq!(exec["aborted_reason"], "obstacle_veto");
    assert!(
        (exec["pose"]["x_m"].as_f64().unwrap() - 0.0).abs() < 1e-6
            && (exec["pose"]["y_m"].as_f64().unwrap() - 1.35).abs() < 1e-6,
        "aborted retrace must refresh pose after leg 2 veto: {exec}"
    );
    assert!(
        (exec["remaining_m"].as_f64().unwrap() - 1.35).abs() < 0.01,
        "remaining_m must reflect post-abort pose: {exec}"
    );

    let posted = server.await.unwrap();
    assert_eq!(posted[0]["kind"], "plushie");
    assert!(!posted[1]["waypoints"].as_array().unwrap().is_empty());

    // 4. Sim look & survey_from_here expose 3-zone forward_zones_m detecting the low red box ahead.
    let mut sim_ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            fixed_camera: true,
            ..Default::default()
        }),
        true,
        "unused".into(),
    )
    .unwrap();
    let look_res = call(&mut sim_ws, "look", json!({})).await;
    assert_eq!(look_res["ok"], true);
    assert_eq!(look_res["forward_zones_m"]["source"], "lidar_and_tof");
    assert!(
        look_res["forward_zones_m"]["center_low_m"]
            .as_f64()
            .unwrap()
            < 0.45,
        "expected center_low_m to flag red box: {look_res}"
    );
    let survey_res = call(&mut sim_ws, "survey_from_here", json!({"stops": 2})).await;
    assert_eq!(survey_res["ok"], true);
    assert!(
        survey_res["stops"][0]["forward_zones_m"]["center_low_m"]
            .as_f64()
            .unwrap()
            < 0.45,
        "expected stop 1 forward_zones_m to report center low box: {survey_res}"
    );
}

#[tokio::test]
async fn check_ready_auto_wakes_standby_and_look_retries_camera_503() {
    let standby_status = reply(
        "GET /status",
        json!({
            "standby": {"mode": "standby", "usb_vbus_off": true},
            "hardware": {"camera": {"mount": "fixed"}, "front_depth": {"enabled": true}},
            "motion": {"lidar": {"forward_clearance_m": null}}
        }),
    );
    let waking_status = reply(
        "GET /status",
        json!({
            "standby": {"mode": "active", "usb_vbus_off": false},
            "hardware": {"camera": {"mount": "fixed"}, "front_depth": {"enabled": true}},
            "motion": {"lidar": {"forward_clearance_m": 0.68}}
        }),
    );
    let awake_status = reply(
        "GET /status",
        json!({
            "standby": {"mode": "active", "usb_vbus_off": false},
            "hardware": {"camera": {"mount": "fixed"}, "front_depth": {"enabled": true}},
            "motion": {"lidar": {"forward_clearance_m": 0.68}}
        }),
    );
    let (mut ws, server) = fixture(vec![
        standby_status,
        reply("POST /wake", json!({"ok": true, "woke": true})),
        waking_status,
        reply("GET /terrain", json!({"summary": {"state": "observed"}})),
        // Now call look: first two snapshot attempts return 503 while rpicam warms up,
        // then two valid frames with advancing x-frame-seq succeed.
        awake_status,
        Reply {
            route: "GET /snapshot.jpg",
            status: 503,
            seq: None,
            bytes: b"camera warming up".to_vec(),
        },
        Reply {
            route: "GET /snapshot.jpg",
            status: 503,
            seq: None,
            bytes: b"camera warming up".to_vec(),
        },
        frame(10),
        frame(11),
    ])
    .await;

    ws.check_ready(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    .expect("check_ready should auto-wake standby and wait for terrain");

    let look = call(&mut ws, "look", json!({})).await;
    assert_eq!(look["ok"], true, "{look}");
    assert_eq!(look["width"], 64);
    assert_eq!(look["height"], 48);
    server.await.unwrap();
}

#[tokio::test]
async fn set_display_posts_oled_and_led_and_activity_fires_when_supported() {
    let oled_status = || {
        reply(
            "GET /status",
            json!({
                "standby": {"mode": "active", "usb_vbus_off": false},
                "hardware": {"camera": {"mount": "fixed"}},
                "oled": {"lines": ["", "", "", ""], "override_active": false},
                "motion": {"lidar": {"forward_clearance_m": 0.72}}
            }),
        )
    };
    let (mut ws, server) = fixture(vec![
        oled_status(),
        reply(
            "POST /oled",
            json!({"ok": true, "lines": ["88% 12.1V ARMED", "Found Totoro!", "   (\\__/)  !", "   (^.^ ) ~<"], "mood": "happy"}),
        ),
        reply("POST /led", json!({"ok": true, "io4": 128, "io5": 0})),
        // Next look pushes automatic activity because /status advertised oled support.
        reply("POST /oled", json!({"ok": true, "preserved_override": true})),
        oled_status(),
        frame(20),
        frame(21),
    ])
    .await;

    ws.check_ready(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let disp = call(
        &mut ws,
        "set_display",
        json!({"text": "Found Totoro!", "mood": "happy", "ttl_s": 60.0, "led_chassis": 128, "led_head": 0}),
    )
    .await;
    assert_eq!(disp["ok"], true, "{disp}");
    assert_eq!(disp["oled"]["mood"], "happy");
    assert_eq!(disp["leds"]["io4"], 128);

    let look = call(&mut ws, "look", json!({})).await;
    assert_eq!(look["ok"], true, "{look}");

    let posted = server.await.unwrap();
    assert_eq!(posted[0]["source"], "llm");
    assert_eq!(posted[0]["text"], "Found Totoro!");
    assert_eq!(posted[1]["io4"], 128);
    assert_eq!(posted[1]["io5"], 0);
    assert_eq!(posted[2]["source"], "activity");
}

#[tokio::test]
async fn scratchpad_bridge_publishes_sensor_inputs_and_uploads_oled_bitmap_file() {
    if !Path::new("/usr/bin/bwrap").is_file() || !Path::new("/usr/bin/python3").is_file() {
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-scratch-bridge-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let notes = dir.join("mouse-notes.md");
    let scratch = crate::scratchpad::Scratchpad::open(crate::scratchpad::ScratchpadConfig::new(
        dir.join("scratchpad"),
        Some(dir.join("tool-images")),
    ))
    .unwrap();

    let (mut ws, server) = fixture(vec![
        reply(
            "GET /status",
            json!({
                "power": {"v_volts": 12.05, "state": "discharging", "tether_state": "disconnected", "level": "ok"},
                "hardware": {"camera": {"mount": "fixed"}},
                "motion": {"motion_enabled": true, "mode": "idle", "lidar": {"forward_clearance_m": 0.91}},
                "oled": {"mode": "pixel", "pixel_capable": true}
            }),
        ),
        reply(
            "POST /oled",
            json!({"ok": true, "mode": "pixel", "custom_bitmap": true, "bitmap_b64": "AAAA"}),
        ),
    ])
    .await;
    ws.notes_path = notes;
    ws = ws.with_scratchpad(Some(scratch));

    let vitals = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(vitals["ok"], true, "{vitals}");

    let run = call(
        &mut ws,
        "scratch_run",
        json!({
            "code": "import json\nfrom PIL import Image, ImageDraw\nv = json.load(open('/in/vitals.json'))\nassert abs(v['battery_v'] - 12.05) < 1e-6\nim = Image.new('1', (128, 32), 0)\nImageDraw.Draw(im).point((0, 0), fill=1)\nImageDraw.Draw(im).point((127, 31), fill=1)\nim.save('/scratch/art.png')\nprint('saved art')\n",
            "preview_images": ["art.png"]
        }),
    )
    .await;
    assert_eq!(run["ok"], true, "{run}");
    assert_eq!(run["preview_images"][0]["path"], "art.png");

    let disp = call(
        &mut ws,
        "set_display",
        json!({"bitmap_file": "art.png", "ttl_s": 30.0}),
    )
    .await;
    assert_eq!(disp["ok"], true, "{disp}");
    assert_eq!(disp["bitmap"]["width"], 128);
    assert_eq!(disp["bitmap"]["height"], 32);
    assert_eq!(disp["bitmap"]["lit_pixels"], 2);
    assert!(
        disp["oled"].get("bitmap_b64").is_none(),
        "should not echo raw base64"
    );
    let preview_sha = disp["oled_preview_sha256"].as_str().expect("preview sha");
    assert!(
        dir.join("tool-images")
            .join(format!("{preview_sha}.png"))
            .is_file()
    );

    let posted = server.await.unwrap();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0]["source"], "llm");
    assert_eq!(posted[0]["ttl_s"], 30.0);
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(posted[0]["bitmap_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded.len(), 512);
    assert_eq!(decoded[0], 0x01, "(0, 0) should set page 0 bit 0");
    assert_eq!(
        decoded[3 * 128 + 127],
        0x80,
        "(127, 31) should set page 3 bit 7"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn set_display_uploads_animated_gif_and_bitmap_files_as_rle_frames() {
    if !Path::new("/usr/bin/bwrap").is_file() || !Path::new("/usr/bin/python3").is_file() {
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-oled-anim-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let notes = dir.join("mouse-notes.md");
    let scratch = crate::scratchpad::Scratchpad::open(crate::scratchpad::ScratchpadConfig::new(
        dir.join("scratchpad"),
        Some(dir.join("tool-images")),
    ))
    .unwrap();

    let (mut ws, server) = fixture(vec![
        reply(
            "POST /oled",
            json!({"ok": true, "mode": "pixel", "custom_bitmap": true, "animation": {"frame_count": 3, "loop": true}}),
        ),
        reply(
            "POST /oled",
            json!({"ok": true, "mode": "pixel", "custom_bitmap": true, "animation": {"frame_count": 2, "loop": false}}),
        ),
    ])
    .await;
    ws.notes_path = notes;
    ws = ws.with_scratchpad(Some(scratch));

    let run = call(
        &mut ws,
        "scratch_run",
        json!({
            "code": r#"
from PIL import Image, ImageDraw
frames = []
for i in range(3):
    im = Image.new("1", (128, 32), 0)
    ImageDraw.Draw(im).rectangle((10 + i * 20, 8, 22 + i * 20, 22), fill=1)
    im.save(f"/scratch/f{i}.png")
    frames.append(im)
frames[0].save("/scratch/waddle.gif", save_all=True, append_images=frames[1:], duration=[150, 250, 150], loop=0)
print("ok")
"#
        }),
    )
    .await;
    assert_eq!(run["ok"], true, "{run}");

    // 1. Animated GIF via bitmap_file auto-expands into frames_rle_b64 + frame_delays_ms.
    let anim_gif = call(
        &mut ws,
        "set_display",
        json!({"bitmap_file": "waddle.gif", "ttl_s": 120.0}),
    )
    .await;
    assert_eq!(anim_gif["ok"], true, "{anim_gif}");
    assert_eq!(anim_gif["animation"]["frame_count"], 3);
    let sha1 = anim_gif["oled_preview_sha256"]
        .as_str()
        .expect("storyboard sha");
    assert!(
        dir.join("tool-images")
            .join(format!("{sha1}.png"))
            .is_file()
    );

    // 2. Explicit frame list via bitmap_files with fps and loop=false.
    let anim_list = call(
        &mut ws,
        "set_display",
        json!({"bitmap_files": ["f0.png", "f2.png"], "fps": 6.0, "loop": false, "ttl_s": 60.0}),
    )
    .await;
    assert_eq!(anim_list["ok"], true, "{anim_list}");
    assert_eq!(anim_list["animation"]["frame_count"], 2);
    assert_eq!(anim_list["animation"]["loop"], false);

    let posted = server.await.unwrap();
    assert_eq!(posted.len(), 2);
    assert_eq!(posted[0]["frames_rle_b64"].as_array().unwrap().len(), 3);
    assert_eq!(posted[0]["frame_delays_ms"], json!([150, 250, 150]));
    assert_eq!(posted[0]["loop"], true);
    assert_eq!(posted[1]["frames_rle_b64"].as_array().unwrap().len(), 2);
    assert_eq!(posted[1]["fps"], 6.0);
    assert_eq!(posted[1]["loop"], false);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn look_after_attaches_post_move_view_and_free_motion_clearance() {
    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-look-after-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    fs::create_dir_all(&dir).unwrap();
    let notes = dir.join("mouse-notes.md");

    let (mut ws, server) = fixture(vec![
        // 1) step(pivot 30, look_after=true) -> GET /status, POST /step, GET /motion (with lidar),
        //    then capture_view -> GET /status, GET /snapshot.jpg x2
        status(),
        Reply {
            status: 202,
            ..reply("POST /step", json!({"ok":true,"step_id":11,"move":"pivot:30.0"}))
        },
        reply(
            "GET /motion",
            json!({
                "mode":"idle",
                "lidar":{"forward_clearance_m":0.784,"reflex_veto":false},
                "last_step":{"step_id":11,"move_spec":"pivot:30.0","stop_reason":"target_reached","settled_at_rest":true,"gyro_deg":30.1,"travel_cm":0.0}
            }),
        ),
        reply(
            "GET /status",
            json!({
                "hardware":{"camera":{"mount":"fixed","projection_calibrated":false}},
                "world":{"pose":{"x_m":0.1,"y_m":0.2,"heading_deg":30.1}},
                "motion":{"motion_enabled":true,"mode":"idle","lidar":{"forward_clearance_m":0.784,"reflex_veto":false}}
            }),
        ),
        frame(20),
        frame(21),
        // 2) goto(dry_run=true, look_after=true) -> must NOT capture a camera frame!
        reply(
            "POST /goto",
            json!({"ok":true,"dry_run":true,"plan":{"goal_world":[0.5,0.0],"total_length_m":0.4}}),
        ),
    ])
    .await;
    ws.notes_path = notes;

    let req = ToolRequest {
        name: "step".into(),
        arguments: json!({"kind":"pivot","angle_deg":30,"look_after":true}),
    };
    let outcome = ws
        .execute_tool(
            &req,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await;
    match outcome {
        Outcome::ToolWithImages { result, images } => {
            assert_eq!(result["ok"], true, "{result}");
            assert_eq!(result["forward_clearance_m"], 0.784);
            assert_eq!(result["reflex_veto"], false);
            assert_eq!(result["look_after"]["ok"], true);
            assert_eq!(result["look_after"]["view_id"], "v1");
            assert_eq!(result["look_after"]["ext"], "jpg");
            assert_eq!(result["look_after"]["forward_clearance_m"], 0.784);
            assert_eq!(images.len(), 1);
            assert_eq!(
                result["look_after"]["sha256"].as_str(),
                Some(images[0].sha256.as_str())
            );
        }
        other => panic!("expected ToolWithImages from look_after, got {other:?}"),
    }

    let dry_req = ToolRequest {
        name: "goto".into(),
        arguments: json!({"x_m":0.5,"y_m":0.0,"dry_run":true,"look_after":true}),
    };
    let dry_out = ws
        .execute_tool(
            &dry_req,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await;
    match dry_out {
        Outcome::Tool(v) => {
            assert_eq!(v["dry_run"], true);
            assert!(v.get("look_after").is_none());
        }
        other => panic!("dry_run with look_after must not capture frame: {other:?}"),
    }

    let posted = server.await.unwrap();
    assert_eq!(posted.len(), 2);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn visual_memory_links_recalls_across_reopen_and_propagates_calibrated_fov() {
    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-views-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    fs::create_dir_all(&dir).unwrap();
    let notes = dir.join("mouse-notes.md");

    let uncal_status = || {
        reply(
            "GET /status",
            json!({
                "hardware":{"camera":{"mount":"fixed","projection_calibrated":false}},
                "world":{"pose":{"x_m":0.0,"y_m":0.0,"heading_deg":90.0}},
                "motion":{"motion_enabled":true,"mode":"idle","lidar":{"forward_clearance_m":0.64}}
            }),
        )
    };
    let cal_status = || {
        reply(
            "GET /status",
            json!({
                "hardware":{"camera":{"mount":"fixed","projection_calibrated":true,"horizontal_fov_deg":118.0}},
                "world":{"pose":{"x_m":0.0,"y_m":0.0,"heading_deg":90.0}},
                "motion":{"motion_enabled":true,"mode":"idle","lidar":{"forward_clearance_m":0.64}}
            }),
        )
    };
    let approx_profile_status = || {
        reply(
            "GET /status",
            json!({
                "hardware":{"camera":{"mount":"fixed","profile_label":"r06-wide-25","projection_calibrated":false,"horizontal_fov_deg":102.0,"vertical_fov_deg":67.0,"pose":{"pitch_deg":-25.0}}},
                "world":{"pose":{"x_m":0.0,"y_m":0.0,"heading_deg":90.0}},
                "motion":{"motion_enabled":true,"mode":"idle","lidar":{"forward_clearance_m":0.64}}
            }),
        )
    };

    let mut script = vec![
        // 1) look -> records v1
        uncal_status(),
        frame(1),
        frame(2),
    ];
    // 2) record_landmark(view_id="latest")
    script.extend(snapshot(1, 0.5));
    script.push(reply("POST /landmarks", json!({"ok":true})));
    // 3) get_map_image uncalibrated (no profile) -> approx_horizontal_fov_deg == null
    script.push(uncal_status());
    script.extend(snapshot(2, 0.5));
    script.push(reply("GET /lidar/sectors", json!({"sectors":[]})));
    // 4) get_map_image calibrated -> approx_horizontal_fov_deg == 118.0, camera_pan_deg == 0.0
    script.push(cal_status());
    script.extend(snapshot(3, 0.5));
    script.push(reply("GET /lidar/sectors", json!({"sectors":[]})));
    // 5) get_map_image with nominal camera_profile (projection_calibrated=false, HFOV=102) -> approx_horizontal_fov_deg == 102.0
    script.push(approx_profile_status());
    script.extend(snapshot(4, 0.5));
    script.push(reply("GET /lidar/sectors", json!({"sectors":[]})));

    let (mut ws, server) = fixture(script).await;
    ws.notes_path = notes.clone();

    let shot = call(&mut ws, "look", json!({})).await;
    assert_eq!(shot["view_id"], "v1", "{shot}");

    let pin = call(
        &mut ws,
        "record_landmark",
        json!({
            "name":"totoro",
            "dx_m":0.4,
            "dy_m":0.0,
            "radius_m":0.1,
            "low_obstacle":false,
            "kind":"plush",
            "note":"Green plush facing robot",
            "view_id":"latest"
        }),
    )
    .await;
    assert_eq!(pin["linked_view_id"], "v1", "{pin}");

    let map_uncal = call(&mut ws, "get_map_image", json!({})).await;
    assert!(map_uncal["space"]["approx_horizontal_fov_deg"].is_null());
    assert!(map_uncal["space"]["camera_pan_deg"].is_null());
    assert_eq!(map_uncal["space"]["recent_views"][0]["view_id"], "v1");
    assert_eq!(
        map_uncal["space"]["recent_views"][0]["landmarks"],
        json!(["totoro"])
    );

    let map_cal = call(&mut ws, "get_map_image", json!({})).await;
    assert_eq!(map_cal["space"]["approx_horizontal_fov_deg"], 118.0);
    assert_eq!(map_cal["space"]["camera_pan_deg"], 0.0);

    let map_approx = call(&mut ws, "get_map_image", json!({})).await;
    assert_eq!(map_approx["space"]["approx_horizontal_fov_deg"], 102.0);
    assert_eq!(map_approx["space"]["camera_pan_deg"], 0.0);
    assert_eq!(map_approx["body"]["camera_profile"]["label"], "r06-wide-25");
    assert_eq!(
        map_approx["body"]["camera_profile"]["projection_calibrated"],
        false
    );

    server.await.unwrap();

    // Reopen fresh workspace pointing at the same session directory (post-compaction/restart).
    let mut reopened = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig::default()),
        false,
        notes,
    )
    .unwrap();
    let list = call(&mut reopened, "recall_view", json!({})).await;
    assert_eq!(list["mode"], "list");
    assert_eq!(list["total_views"], 1);
    assert_eq!(list["views"][0]["view_id"], "v1");

    let recall_req = ToolRequest {
        name: "recall_view".into(),
        arguments: json!({"landmark":"TOTORO"}),
    };
    let recalled = reopened
        .execute_tool(
            &recall_req,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await;
    match recalled {
        Outcome::ToolWithImages { result, images } => {
            assert_eq!(result["ok"], true);
            assert_eq!(result["mode"], "recall");
            assert_eq!(result["view_id"], "v1");
            assert_eq!(result["landmarks"], json!(["totoro"]));
            assert_eq!(result["ext"], "jpg");
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].media_type, "image/jpeg");
        }
        other => panic!("expected recalled ToolWithImages, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn oled_viz_pushes_survey_compass_and_route_progress_bitmaps_when_supported() {
    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-oled-viz-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    fs::create_dir_all(&dir).unwrap();

    let (mut ws, server) = fixture(vec![
        // 1) goto -> push_oled_activity ("Driving to goal"), GET /status, POST /goto,
        //    push_oled_bitmap (route map), GET /motion (settled)
        reply("POST /oled", json!({"ok":true})),
        status(),
        Reply {
            status: 202,
            ..reply(
                "POST /goto",
                json!({
                    "ok": true,
                    "step_id": 9,
                    "move": "path:0.400,0.000;0.700,0.200",
                    "plan": {
                        "truncated": false,
                        "move_spec": "path:0.400,0.000;0.700,0.200",
                        "world_waypoints": [[0.0, 0.0], [0.4, 0.0], [0.7, 0.2]]
                    }
                }),
            )
        },
        reply("POST /oled", json!({"ok":true})),
        reply(
            "GET /motion",
            json!({
                "mode": "idle",
                "lidar": {"forward_clearance_m": 0.9, "reflex_veto": false},
                "last_step": {
                    "step_id": 9,
                    "move_spec": "path:0.400,0.000;0.700,0.200",
                    "stop_reason": "target_reached",
                    "settled_at_rest": true,
                    "travel_cm": 75.0,
                    "gyro_deg": 12.0
                }
            }),
        ),
        // 2) survey_from_here (2 stops, include_depth=false, return_to_start=false):
        //    push_oled_activity ("Peeking sector..."), initial vitals /status, start_pose /status,
        //    initial compass POST /oled, pivot -45 (/status, POST /step, GET /motion),
        //    stop 1 (/status, snapshot x2, compass POST /oled),
        //    pivot +45 (/status, POST /step, GET /motion),
        //    stop 2 (/status, snapshot x2, compass POST /oled),
        //    end_pose /status, final compass POST /oled
        reply("POST /oled", json!({"ok":true})),
        status(),
        status(),
        reply("POST /oled", json!({"ok":true})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /step", json!({"ok":true,"step_id":10,"move":"pivot:-45.0"}))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{"step_id":10,"move_spec":"pivot:-45.0","stop_reason":"target_reached","settled_at_rest":true}}),
        ),
        status(),
        frame(1),
        frame(2),
        reply("POST /oled", json!({"ok":true})),
        status(),
        Reply {
            status: 202,
            ..reply("POST /step", json!({"ok":true,"step_id":11,"move":"pivot:45.0"}))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{"step_id":11,"move_spec":"pivot:45.0","stop_reason":"target_reached","settled_at_rest":true}}),
        ),
        status(),
        frame(3),
        frame(4),
        reply("POST /oled", json!({"ok":true})),
        status(),
        reply("POST /oled", json!({"ok":true})),
    ])
    .await;
    ws.oled_supported = true;
    ws.notes_path = dir.join("mouse-notes.md");

    let g = call(&mut ws, "goto", json!({"x_m": 0.7, "y_m": 0.2})).await;
    assert_eq!(g["ok"], true, "{g}");

    let s = call(
        &mut ws,
        "survey_from_here",
        json!({"angles_deg": [-45, 0], "include_depth": false, "return_to_start": false}),
    )
    .await;
    assert_eq!(s["ok"], true, "{s}");
    assert_eq!(s["stops_completed"], 2);

    let posted = server.await.unwrap();
    let bitmaps: Vec<&Value> = posted
        .iter()
        .filter(|b| b.get("bitmap_b64").and_then(Value::as_str).is_some())
        .collect();
    // 1 route progress bitmap + 4 survey compass bitmaps (start, stop 1, stop 2, complete) = 5 bitmaps!
    assert_eq!(bitmaps.len(), 5, "expected 5 OLED bitmaps, got {bitmaps:?}");
    for b in &bitmaps {
        assert_eq!(b["source"], "activity");
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b["bitmap_b64"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded.len(), 512);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn step_reverse_dispatches_bounded_move_works_in_sim_and_live_get_retries_transient_drop() {
    // 1. Live mode: reverse <= 0.20 dispatches POST /step reverse:0.150; > 0.20 rejected.
    let (mut ws, server) = fixture(vec![
        status(),
        status(),
        Reply {
            status: 202,
            ..reply("POST /step", json!({"ok":true,"step_id":33,"move":"reverse:0.150"}))
        },
        reply(
            "GET /motion",
            json!({"mode":"idle","last_step":{"step_id":33,"move_spec":"reverse:0.150","stop_reason":"target_reached","settled_at_rest":true,"travel_cm":15.0}}),
        ),
    ])
    .await;

    let too_far = call(
        &mut ws,
        "step",
        json!({"kind": "reverse", "distance_m": 0.25}),
    )
    .await;
    assert_eq!(too_far["ok"], false, "{too_far}");

    let ok = call(
        &mut ws,
        "step",
        json!({"kind": "reverse", "distance_m": 0.15}),
    )
    .await;
    assert_eq!(ok["ok"], true, "{ok}");
    let bodies = server.await.unwrap();
    assert!(
        bodies
            .iter()
            .any(|b| b["move"].as_str() == Some("reverse:0.150")),
        "expected reverse:0.150 in {bodies:?}"
    );

    // 2. Simulated mode: reverse moves backward along heading without rotating heading_deg.
    let sim_dir = std::env::temp_dir().join(format!(
        "playtime-mouse-rev-sim-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let mut sim_ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..Default::default()
        }),
        true,
        sim_dir.join("mouse-notes.md"),
    )
    .unwrap();
    let start_y = sim_ws.sim.as_ref().unwrap().pose.position.y_m;
    let start_h = sim_ws.sim.as_ref().unwrap().pose.heading_deg;
    let rev = call(
        &mut sim_ws,
        "step",
        json!({"kind": "reverse", "distance_m": 0.15}),
    )
    .await;
    assert_eq!(rev["ok"], true, "{rev}");
    assert_eq!(rev["move"], "reverse:0.150");
    let after = sim_ws.sim.as_ref().unwrap().pose;
    assert!((after.position.y_m - (start_y - 0.15)).abs() < 1e-6);
    assert!((after.heading_deg - start_h).abs() < 1e-6);
    let _ = fs::remove_dir_all(&sim_dir);

    // 3. Transient transport drop on an idempotent GET retries once and succeeds.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        // First connection: accept, read request, drop immediately without response (simulating keep-alive EOF).
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 512];
        let _ = s1.read(&mut buf).await;
        drop(s1);
        // Second connection: return valid 200 JSON.
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = s2.read(&mut buf).await;
        let body = r#"{"sectors":[]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        s2.write_all(resp.as_bytes()).await.unwrap();
    });
    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-get-retry-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let retry_ws = MouseWorkspace::open(
        MouseTarget::Live {
            base_url: format!("http://{addr}"),
        },
        true,
        dir.join("mouse-notes.md"),
    )
    .unwrap();
    let got = retry_ws
        .live_get_json(
            "/lidar/sectors",
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .expect("transient GET drop should retry once and succeed");
    assert_eq!(got["sectors"], json!([]));
    srv.await.unwrap();
    let _ = fs::remove_dir_all(&dir);

    // 4. dispatch_motion survives transient GET /motion transport drops without wedging
    //    `previous_motion_unconfirmed`.
    let m_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let m_addr = m_listener.local_addr().unwrap();
    let m_srv = tokio::spawn(async move {
        let mut motion_polls = 0u8;
        for _ in 0..8 {
            let Ok((mut s, _)) = m_listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /motion ") {
                motion_polls += 1;
                if motion_polls <= 3 {
                    // Drop the first 3 /motion TCP attempts (exhausting 1 live_get_bytes call
                    // + triggering dispatch_motion's poll-loop retry!).
                    drop(s);
                    continue;
                }
                let body = r#"{"mode":"idle","last_step":{"step_id":77,"move_spec":"pivot:30.0","stop_reason":"target_reached","settled_at_rest":true,"travel_cm":0.0,"gyro_deg":29.5}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                break;
            }
            let (code, body) = if first.starts_with("GET /status ") {
                (
                    "200 OK",
                    r#"{"hardware":{"camera":{"mount":"fixed"}},"power":{"tether_state":"disconnected","state":"discharging","v_volts":11.9},"motion":{"motion_enabled":true,"mode":"idle","lidar":{"forward_clearance_m":0.9,"forward_coverage_ok":true,"reflex_veto":false}}}"#,
                )
            } else if first.starts_with("POST /step ") {
                (
                    "202 Accepted",
                    r#"{"ok":true,"step_id":77,"move":"pivot:30.0"}"#,
                )
            } else {
                ("200 OK", r#"{"ok":true}"#)
            };
            let resp = format!(
                "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    let m_dir = std::env::temp_dir().join(format!(
        "playtime-mouse-motion-poll-retry-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let mut m_ws = MouseWorkspace::open(
        MouseTarget::Live {
            base_url: format!("http://{m_addr}"),
        },
        true,
        m_dir.join("mouse-notes.md"),
    )
    .unwrap();
    let step_res = call(
        &mut m_ws,
        "step",
        json!({"kind": "pivot", "angle_deg": 30.0}),
    )
    .await;
    assert_eq!(step_res["ok"], true, "{step_res}");
    assert!(
        !m_ws.motion_dispatched,
        "recovered /motion poll must clear motion_dispatched"
    );
    m_srv.await.unwrap();
    let _ = fs::remove_dir_all(&m_dir);
}

#[tokio::test]
async fn retrace_loop_pruning_world_heading_landmarks_and_far_viewpoint_truncation() {
    // 1. Out-and-back loop trail returning close to start:
    //    (0,0) -> (-0.50, 0.15) -> (-1.00, 0.30) -> (-0.70, 0.36) -> (-0.37, 0.28)
    let loop_trail = json!([
        {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0},
        {"x_m": -0.20, "y_m": 0.06, "heading_deg": 280.0},
        {"x_m": -0.45, "y_m": 0.13, "heading_deg": 280.0},
        {"x_m": -0.75, "y_m": 0.22, "heading_deg": 280.0},
        {"x_m": -1.00, "y_m": 0.30, "heading_deg": 247.0},
        {"x_m": -0.80, "y_m": 0.35, "heading_deg": 67.0},
        {"x_m": -0.55, "y_m": 0.35, "heading_deg": 67.0},
        {"x_m": -0.37, "y_m": 0.34, "heading_deg": 45.0}
    ]);
    // 40x40 grid at 0.10 m covering [-2.0, 2.0) x [-2.0, 2.0)
    let free_cells = ".".repeat(40 * 40);
    // Add an occupied wall across y in [0.18..0.28], x in [-0.70..0.10] blocking direct return
    // (including a tight 0.17 m gap between (-0.37, 0.28) and (-0.45, 0.13) across the wall).
    let mut walled_bytes = vec![b'.'; 40 * 40];
    for c in 13..=21 {
        walled_bytes[22 * 40 + c] = b'#';
    }
    let walled_cells = String::from_utf8(walled_bytes).unwrap();
    let end_pose = json!({"x_m": -0.37, "y_m": 0.34, "heading_deg": 45.0});
    let stop2_pose = json!({"x_m": -1.012, "y_m": 0.299, "heading_deg": 247.4});
    let origin_pose = json!({"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0});
    let far_vp = json!({
        "id": "A",
        "pose": {"x_m": 0.0, "y_m": 1.45, "heading_deg": 0.0},
        "path_world": [[0.0, 0.0], [0.0, 0.02], [0.0, 0.60], [0.0, 1.45]],
        "predicted_unknown_m2": 1.25
    });

    let make_map = |rev: u64, pose: Value, cells: &str, trail: Value| {
        reply(
            "GET /map?cells=1",
            json!({
                "revision": rev,
                "pose": pose,
                "trail": trail,
                "grid": {"cols": 40, "rows": 40, "min_x_m": -2.0, "min_y_m": -2.0, "cell_m": 0.1, "cells": cells},
                "landmarks": []
            }),
        )
    };
    let make_views = |rev: u64, pose: Value, vps: Value| {
        reply(
            "GET /viewpoints",
            json!({"revision": rev, "pose": pose, "viewpoints": vps}),
        )
    };

    let (mut ws, server) = fixture(vec![
        // (1) Free-space loop shortcut preview -> 1 short leg directly to (0,0)
        make_map(10, end_pose.clone(), &free_cells, loop_trail.clone()),
        make_views(10, end_pose.clone(), json!([])),
        // (2) Walled loop preview -> refuses to cut through '#' wall, stays longer than direct 0.46 m
        make_map(11, end_pose.clone(), &walled_cells, loop_trail.clone()),
        make_views(11, end_pose.clone(), json!([])),
        // (3) record_landmark via world_heading_deg vs bearing_deg at heading 247.4°
        make_map(12, stop2_pose.clone(), &free_cells, loop_trail.clone()),
        make_views(12, stop2_pose.clone(), json!([])),
        reply("POST /landmarks", json!({"ok": true, "landmark": {"name": "rear_world"}})),
        make_map(12, stop2_pose.clone(), &free_cells, loop_trail.clone()),
        make_views(12, stop2_pose.clone(), json!([])),
        reply("POST /landmarks", json!({"ok": true, "landmark": {"name": "rear_rel"}})),
        // Validation errors (fetch map first)
        make_map(12, stop2_pose.clone(), &free_cells, loop_trail.clone()),
        make_views(12, stop2_pose.clone(), json!([])),
        make_map(12, stop2_pose.clone(), &free_cells, loop_trail.clone()),
        make_views(12, stop2_pose.clone(), json!([])),
        // (4) Far viewpoint (> 1.2 m) offered as truncated=true, route_available=true, then executed
        status(),
        make_map(20, origin_pose.clone(), &free_cells, json!([])),
        make_views(20, origin_pose.clone(), json!([far_vp.clone()])),
        reply("GET /lidar/sectors", json!({"scan_age_ms": 15, "sectors": [{"bearing_deg": 0, "min_m": 2.0, "masked": false}]})),
        make_map(20, origin_pose.clone(), &free_cells, json!([])),
        make_views(20, origin_pose.clone(), json!([far_vp])),
        status(),
        reply("POST /path", json!({"ok": true, "step_id": 88})),
        reply("GET /motion", json!({"mode": "idle", "last_step": {"step_id": 88, "stop_reason": "target_reached", "settled_at_rest": true, "travel_cm": 118.0}})),
    ])
    .await;

    // 1a) Free-space loop shortcut collapses ~2.0 m out-and-back down to ~0.46 m in 1 leg.
    let free_preview = call(&mut ws, "goto", json!({"target": "start", "dry_run": true})).await;
    assert_eq!(free_preview["ok"], true, "{free_preview}");
    assert_eq!(free_preview["legs_planned"], 1, "{free_preview}");
    assert!(
        free_preview["total_length_m"].as_f64().unwrap() < 0.55,
        "expected free-space loop shortcut to avoid out-and-back detour: {free_preview}"
    );

    // 1b) Wall separating current pose from start prevents cutting through the wall.
    let wall_preview = call(&mut ws, "goto", json!({"target": "start", "dry_run": true})).await;
    assert_eq!(wall_preview["ok"], true, "{wall_preview}");
    assert!(
        wall_preview["total_length_m"].as_f64().unwrap() > 0.90,
        "occupied wall must prevent straight shortcut across the wall: {wall_preview}"
    );

    // 2) world_heading_deg=67.4 at pose heading=247.4° matches bearing_deg=180.0° (+180° rear).
    let pin_world = call(
        &mut ws,
        "record_landmark",
        json!({"name": "rear_world", "world_heading_deg": 67.4, "range_m": 0.8, "radius_m": 0.2, "low_obstacle": false}),
    )
    .await;
    assert_eq!(pin_world["ok"], true, "{pin_world}");
    assert!(
        (pin_world["resolved_from_pose"]["world_heading_deg"]
            .as_f64()
            .unwrap()
            - 67.4)
            .abs()
            < 0.2,
        "{pin_world}"
    );
    assert!(
        pin_world["resolved_from_pose"]["bearing_deg"]
            .as_f64()
            .unwrap()
            .abs()
            > 179.5,
        "{pin_world}"
    );

    let pin_rel = call(
        &mut ws,
        "record_landmark",
        json!({"name": "rear_rel", "bearing_deg": 180.0, "range_m": 0.8, "radius_m": 0.2, "low_obstacle": false}),
    )
    .await;
    assert_eq!(pin_rel["ok"], true, "{pin_rel}");

    // Conflicting heading + bearing and range_m-only must fail cleanly.
    let bad_both = call(
        &mut ws,
        "record_landmark",
        json!({"name": "bad1", "bearing_deg": 0.0, "world_heading_deg": 90.0, "range_m": 0.5, "radius_m": 0.1, "low_obstacle": false}),
    )
    .await;
    assert_eq!(bad_both["ok"], false, "{bad_both}");
    let bad_range = call(
        &mut ws,
        "record_landmark",
        json!({"name": "bad2", "range_m": 0.5, "radius_m": 0.1, "low_obstacle": false}),
    )
    .await;
    assert_eq!(bad_range["ok"], false, "{bad_range}");

    // 3) Far viewpoint (1.45 m) is offered as route_available=true with truncated=true and drives a <= 1.18 m prefix.
    let map_res = call(&mut ws, "get_map_image", json!({})).await;
    let vp_a = &map_res["space"]["viewpoints"][0];
    assert_eq!(vp_a["id"], "A", "{vp_a}");
    assert_eq!(vp_a["route_available"], true, "{vp_a}");
    assert_eq!(vp_a["truncated"], true, "{vp_a}");
    assert!(vp_a["route_error"].is_null(), "{vp_a}");

    let nav_res = call(
        &mut ws,
        "navigate_to_viewpoint",
        json!({"id": "A", "revision": 20}),
    )
    .await;
    assert_eq!(nav_res["ok"], true, "{nav_res}");
    assert_eq!(nav_res["truncated"], true, "{nav_res}");
    assert_eq!(nav_res["partial_segment"], true, "{nav_res}");
    assert_eq!(nav_res["destination_reached"], false, "{nav_res}");

    let posted = server.await.unwrap();
    // posted[0] = rear_world, posted[1] = rear_rel, posted[2] = /path waypoints
    assert!(
        (posted[0]["x_m"].as_f64().unwrap() - posted[1]["x_m"].as_f64().unwrap()).abs() < 1e-6
            && (posted[0]["y_m"].as_f64().unwrap() - posted[1]["y_m"].as_f64().unwrap()).abs()
                < 1e-6,
        "world_heading_deg=67.4 and bearing_deg=180 at heading 247.4 must match: {} vs {}",
        posted[0],
        posted[1]
    );
    let wps = posted[2]["waypoints"].as_array().unwrap();
    assert!(!wps.is_empty(), "{posted:?}");
    let last_wp = wps.last().unwrap();
    let rad = last_wp["dx_m"]
        .as_f64()
        .unwrap()
        .hypot(last_wp["dy_m"].as_f64().unwrap());
    assert!(
        (1.15..=1.20).contains(&rad),
        "truncated viewpoint path should step ~1.18 m toward 1.45 m goal, got {rad}: {wps:?}"
    );
}

#[tokio::test]
async fn power_off_tool_is_always_confirm_gated_and_refused_in_sim() {
    // Live workspace: power_off must NEVER POST /shutdown directly; returns pending_confirmation.
    let (mut ws, server) = fixture(vec![]).await;
    let res = call(
        &mut ws,
        "power_off",
        json!({"reason": "finished exploring for the evening"}),
    )
    .await;
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["pending_confirmation"], true, "{res}");
    assert_eq!(res["action"], "power_off");
    assert_eq!(res["reason"], "finished exploring for the evening");
    let posted = server.await.unwrap();
    assert!(
        posted.is_empty(),
        "power_off tool must never dispatch POST /shutdown unilaterally: {posted:?}"
    );

    // Simulated workspace: refused cleanly with simulated_rover.
    let mut sim_ws = MouseWorkspace::open(
        MouseTarget::Simulated(SimMouseConfig::default()),
        true,
        "unused".into(),
    )
    .unwrap();
    let sim_res = call(&mut sim_ws, "power_off", json!({})).await;
    assert_eq!(sim_res["ok"], false, "{sim_res}");
    assert_eq!(sim_res["reason"], "simulated_rover");
}

#[tokio::test]
async fn map_and_vitals_surface_tracked_low_obstacles_while_keeping_fusion_compact() {
    let status_reply = || {
        reply(
            "GET /status",
            json!({
                "world": {
                    "revision": 3,
                    "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0},
                    "fusion": {
                        "live_tof_available": true,
                        "live_tof_tilt_applied": false,
                        "live_tof_low_points": 2,
                        "live_tof_drop_points": 1,
                        "nearest_tof_low_m": 0.42,
                        "nearest_tof_drop_m": 0.28,
                        "tracked_low_obstacles": 3,
                        "low_points_body_m": [[0.02, 0.42, 0.058], [-0.03, 0.44, 0.061]],
                        "drop_points_body_m": [[0.0, 0.28, -0.14]]
                    }
                },
                "motion": {"motion_enabled": true, "mode": "idle", "lidar": {"forward_clearance_m": 1.16}}
            }),
        )
    };
    let map_reply = || {
        reply(
            "GET /map?cells=1",
            json!({
                "revision": 3,
                "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0},
                "trail": [{"x_m": 0.0, "y_m": 0.0}],
                "grid": {"cols": 4, "rows": 4, "min_x_m": -1.0, "min_y_m": -1.0, "cell_m": 0.5, "cells": "................"},
                "landmarks": [],
                "tracked_low_obstacles": [
                    {"id": 1, "x_m": 0.04, "y_m": 0.42, "z_m": 0.058, "radius_m": 0.126, "state": "observed", "hits": 14},
                    {"id": 2, "x_m": null, "y_m": 0.20, "z_m": 0.05, "radius_m": 0.1, "state": "observed", "hits": 2},
                    {"id": 3, "x_m": -0.35, "y_m": 0.55, "z_m": 0.052, "radius_m": 0.10, "state": "remembered", "hits": 8},
                    {"id": 4, "x_m": 0.30, "y_m": 0.60, "z_m": 0.048, "radius_m": 0.09, "state": "éééééééééééééééééééé", "hits": 4},
                    {"id": 5, "x_m": 1e100, "y_m": 0.0, "z_m": 0.05, "radius_m": 0.1, "state": "recheck", "hits": 1}
                ]
            }),
        )
    };
    let views_reply = || {
        reply(
            "GET /viewpoints",
            json!({"revision": 3, "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0}, "viewpoints": []}),
        )
    };

    // Also verify a dense 24-pin + 26-track map stays under the 7,600 B result budget.
    let dense_landmarks: Vec<Value> = (1..=24)
        .map(|i| {
            json!({
                "name": format!("landmark_item_{i:02}"),
                "x_m": (i as f64) * 0.03,
                "y_m": 0.4 + (i as f64) * 0.02,
                "radius_m": 0.08,
                "low_obstacle": i % 2 == 0,
                "kind": "object"
            })
        })
        .collect();
    let dense_tracks: Vec<Value> = (1..=26)
        .map(|i| {
            json!({
                "id": i,
                "x_m": -(i as f64) * 0.02,
                "y_m": 0.3 + (i as f64) * 0.02,
                "z_m": 0.055,
                "radius_m": 0.11,
                "state": if i % 3 == 0 { "recheck" } else { "observed" },
                "hits": i + 2
            })
        })
        .collect();
    let dense_map_reply = reply(
        "GET /map?cells=1",
        json!({
            "revision": 4,
            "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0},
            "trail": [{"x_m": 0.0, "y_m": 0.0}],
            "grid": {"cols": 4, "rows": 4, "min_x_m": -1.0, "min_y_m": -1.0, "cell_m": 0.5, "cells": "................"},
            "landmarks": dense_landmarks,
            "tracked_low_obstacles": dense_tracks
        }),
    );
    let dense_views_reply = reply(
        "GET /viewpoints",
        json!({"revision": 4, "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0}, "viewpoints": []}),
    );

    let (mut ws, server) = fixture(vec![
        // 1) get_vitals
        status_reply(),
        // 2) get_map_state
        status_reply(),
        // 3) get_map_image (with malformed entries + UTF-8 state)
        status_reply(),
        map_reply(),
        views_reply(),
        reply("GET /lidar/sectors", json!({"sectors": []})),
        // 4) get_map_image (dense 24 pins + 26 tracks budget fit)
        status_reply(),
        dense_map_reply,
        dense_views_reply,
        reply("GET /lidar/sectors", json!({"sectors": []})),
    ])
    .await;

    let expected_fusion = json!({
        "live_tof_available": true,
        "live_tof_tilt_applied": false,
        "live_tof_low_points": 2,
        "live_tof_drop_points": 1,
        "nearest_tof_low_m": 0.42,
        "nearest_tof_drop_m": 0.28,
        "tracked_low_obstacles": 3
    });

    let vitals = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(vitals["world"]["fusion"], expected_fusion);

    let state = call(&mut ws, "get_map_state", json!({})).await;
    assert_eq!(state["world"]["fusion"], expected_fusion);

    let img_json = call(&mut ws, "get_map_image", json!({})).await;
    assert_eq!(img_json["body"]["world"]["fusion"], expected_fusion);
    let tracks = img_json["space"]["tracked_low_obstacles"]
        .as_array()
        .expect("tracked_low_obstacles in get_map_image space");
    assert_eq!(tracks.len(), 3, "valid tracks only: {tracks:?}");
    assert_eq!(tracks[0]["id"], 1);
    assert_eq!(tracks[0]["state"], "observed");
    assert_eq!(tracks[1]["id"], 3);
    assert_eq!(tracks[1]["state"], "remembered");
    assert!(tracks[2]["state"].as_str().unwrap().len() <= 32);
    assert_eq!(img_json["space"]["invalid_tracked_low_obstacles"], 2);

    let dense_img = call(&mut ws, "get_map_image", json!({})).await;
    let encoded_len = serde_json::to_vec(&dense_img).unwrap().len();
    assert!(
        encoded_len <= 7_600,
        "dense map JSON must fit 2-tool 8 KiB budget, got {encoded_len} bytes"
    );
    assert_eq!(dense_img["space"]["revision"], 4);
    assert_eq!(dense_img["body"]["world"]["fusion"], expected_fusion);
    assert!(
        dense_img["space"]["more_tracked_low_obstacles"]
            .as_u64()
            .unwrap_or(0)
            >= 2
    );
    server.await.unwrap();
}

#[tokio::test]
async fn get_vitals_dual_tof_fits_two_tool_budget_and_handles_invalid_and_failed_rear_refresh() {
    let raw_front = [[300u16; 8]; 8];
    let raw_rear = [[250u16; 8]; 8];
    let raw_zero = [[0u16; 8]; 8];
    let kinds_rear = [["floor"; 8]; 8];
    let recent_steps: Vec<Value> = (1..=6)
        .map(|i| {
            json!({
                "step_id": i,
                "move_spec": format!("waypoint:+0.{i}2,+0.25"),
                "stop_reason": "target_reached",
                "travel_cm": 24.5,
                "gyro_deg": 12.3,
                "duration_ms": 1820,
                "settled": true,
                "start_pose": {"x_m": 0.1 * i as f64, "y_m": 0.2 * i as f64, "heading_deg": 15.0},
                "end_pose": {"x_m": 0.1 * i as f64 + 0.12, "y_m": 0.2 * i as f64 + 0.25, "heading_deg": 27.3}
            })
        })
        .collect();
    let rich_status = || {
        reply(
            "GET /status",
            json!({
                "uptime_s": 1245.5,
                "sensor_rig": "centered",
                "hardware": {
                    "camera": {"mount": "fixed", "source": "rpicam", "horizontal_fov_deg": 102.0, "vertical_fov_deg": 67.0},
                    "lidar": {"height_mm": 150.0},
                    "front_depth": {
                        "enabled": true,
                        "calibration": "mouse_r06_3p5_v1",
                        "mount": {"forward_mm": 101.5, "height_mm": 107.0, "yaw_right_deg": 5.8, "pitch_down_deg": 8.5, "roll_right_down_deg": 0.0}
                    },
                    "rear_depth": {
                        "enabled": true,
                        "calibration": "mouse_r02_rear_15_v1",
                        "rotate_180": true,
                        "mount": {"forward_mm": -104.2, "height_mm": 109.0, "yaw_right_deg": 180.0, "pitch_down_deg": 15.0, "roll_right_down_deg": 0.0}
                    }
                },
                "host": {"cpu_usage_ratio": 0.14, "cpu_temp_c": 48.2, "cpu_freq_mhz": 1500.0, "cpu_governor": "ondemand", "cpu_cores": 4, "mem_used_mib": 320, "mem_total_mib": 4096},
                "power": {"v_volts": 11.82, "state": "discharging", "tether_state": "disconnected", "soc_pct": 74.0, "remaining_wh": 11.8},
                "world": {
                    "revision": 9,
                    "pose": {"x_m": 0.4, "y_m": 0.8, "heading_deg": 35.0},
                    "fusion": {
                        "live_tof_available": true,
                        "live_tof_age_ms": 20,
                        "live_tof_tilt_applied": true,
                        "live_tof_low_points": 2,
                        "live_tof_drop_points": 0,
                        "nearest_tof_low_m": 0.42,
                        "tracked_low_obstacles": 1,
                        "low_points_body_m": [[0.0, 0.42, 0.06], [0.05, 0.43, 0.06]],
                        "drop_points_body_m": [],
                        "rear_tof_available": true,
                        "rear_tof_age_ms": 18,
                        "rear_tof_tilt_applied": true,
                        "rear_tof_low_points": 3,
                        "rear_tof_drop_points": 1,
                        "nearest_rear_tof_low_m": 0.31,
                        "nearest_rear_tof_drop_m": 0.26,
                        "rear_low_points_body_m": [[0.0, -0.31, 0.05]],
                        "rear_drop_points_body_m": [[0.0, -0.26, -0.14]]
                    }
                },
                "motion": {
                    "motion_enabled": true,
                    "mode": "idle",
                    "lidar": {"forward_clearance_m": 1.12},
                    "recent_steps": recent_steps
                }
            }),
        )
    };
    let front_terrain_reply = || {
        reply(
            "GET /terrain",
            json!({
                "summary": {"state": "observed", "age_ms": 15, "finding": "consistent", "supported": 24, "low": 0, "raised": 0},
                "depth": {"raw_mm": raw_front}
            }),
        )
    };
    let rear_ok_reply = reply(
        "GET /terrain/rear",
        json!({
            "available": true,
            "age_ms": 25,
            "stamp": {"seq": 40, "valid": true},
            "depth": {"raw_mm": raw_rear},
            "cell_kinds": kinds_rear,
            "live_hazard": {"available": true, "tilt_applied": true, "low_points": 3, "drop_points": 1, "nearest_low_m": 0.31, "nearest_drop_m": 0.26}
        }),
    );
    let rear_invalid_reply = reply(
        "GET /terrain/rear",
        json!({
            "available": true,
            "age_ms": 18,
            "stamp": {"seq": 41, "valid": false},
            "depth": {"raw_mm": raw_zero},
            "cell_kinds": kinds_rear,
            "live_hazard": {"available": false, "low_points": 0, "drop_points": 0}
        }),
    );
    let rear_503_reply = Reply {
        route: "GET /terrain/rear",
        status: 503,
        seq: None,
        bytes: br#"{"error":"rear depth busy"}"#.to_vec(),
    };

    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-rear-vitals-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let scratch_root = dir.join("scratchpad");
    let scratch = crate::scratchpad::Scratchpad::open(crate::scratchpad::ScratchpadConfig::new(
        scratch_root.clone(),
        None,
    ))
    .unwrap();

    let (mut ws, server) = fixture(vec![
        // 1) Default get_vitals (include_terrain omitted) -> no /terrain or /terrain/rear calls.
        rich_status(),
        // 2) Dual-terrain get_vitals with 6 rich recent_steps -> must fit 7,600 B tool-msg budget.
        rich_status(),
        front_terrain_reply(),
        rear_ok_reply,
        // 3) Invalid rear frame -> rear_terrain.ok == false, raw_mm suppressed.
        rich_status(),
        front_terrain_reply(),
        rear_invalid_reply,
        // 4) Failed rear refresh (503) -> front survives, rear_terrain.ok == false, scratchpad updated.
        rich_status(),
        front_terrain_reply(),
        rear_503_reply,
    ])
    .await;
    ws = ws.with_scratchpad(Some(scratch));

    let v_default = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(v_default["rear_depth"]["enabled"], true);
    assert_eq!(
        v_default["world"]["fusion"]["nearest_rear_tof_drop_m"],
        0.26
    );
    assert!(
        v_default["world"]["fusion"]
            .get("rear_low_points_body_m")
            .is_none()
    );
    assert!(
        v_default["world"]["fusion"]
            .get("rear_drop_points_body_m")
            .is_none()
    );
    assert!(v_default.get("rear_terrain").is_none());

    let v_dual = call(&mut ws, "get_vitals", json!({"include_terrain": true})).await;
    let encoded_msg_len = encoded_vitals_tool_message_bytes(&v_dual);
    assert!(
        encoded_msg_len <= MAX_VITALS_TOOL_MSG_BYTES,
        "dual-terrain vitals must fit 2-tool controller budget (<= {MAX_VITALS_TOOL_MSG_BYTES} B), got {encoded_msg_len} B"
    );
    assert_eq!(v_dual["front_terrain"]["ok"], true);
    assert_eq!(v_dual["rear_terrain"]["ok"], true);
    assert_eq!(
        v_dual["rear_terrain"]["live_hazard"]["nearest_drop_m"],
        0.26
    );
    assert_eq!(v_dual["world"]["fusion"]["nearest_rear_tof_drop_m"], 0.26);

    let v_invalid = call(&mut ws, "get_vitals", json!({"include_terrain": true})).await;
    assert_eq!(v_invalid["front_terrain"]["ok"], true);
    assert_eq!(v_invalid["rear_terrain"]["ok"], false);
    assert_eq!(v_invalid["rear_terrain"]["valid"], false);
    assert!(v_invalid["rear_terrain"].get("raw_mm").is_none());
    assert!(v_invalid["rear_terrain"].get("grid_note").is_none());

    let v_err = call(&mut ws, "get_vitals", json!({"include_terrain": true})).await;
    assert_eq!(v_err["front_terrain"]["ok"], true);
    assert_eq!(v_err["rear_terrain"]["ok"], false);
    let scratch_rear = scratch_root.join("in").join("rear_terrain.json");
    let saved: Value = serde_json::from_slice(&fs::read(&scratch_rear).unwrap()).unwrap();
    assert_eq!(
        saved["ok"], false,
        "failed rear refresh must overwrite prior scratchpad frame: {saved}"
    );
    let _ = fs::remove_dir_all(&dir);

    server.await.unwrap();
}

#[tokio::test]
async fn console_vitals_set_console_reset_map_lift_veto_and_map_tactile_overlays() {
    let console_status = |lift_latched: bool, lift_hold: bool, pose_uncertain: bool| {
        reply(
            "GET /status",
            json!({
                "uptime_s": 512.0,
                "sensor_rig": "centered",
                "hardware": {"camera": {"mount": "fixed"}},
                "power": {"v_volts": 12.02, "state": "discharging", "tether_state": "disconnected", "level": "ok"},
                "motion": {
                    "motion_enabled": true,
                    "mode": "idle",
                    "lift_latched": lift_latched,
                    "lift_event_id": if lift_latched { json!(7) } else { Value::Null },
                    "lidar": {"forward_clearance_m": 0.95}
                },
                "world": {
                    "revision": 5,
                    "map_epoch": 2,
                    "pose": {"x_m": 0.1, "y_m": 0.2, "heading_deg": 0.0},
                    "pose_uncertain": pose_uncertain,
                    "pose_uncertain_reason": if pose_uncertain { json!("console_lift") } else { Value::Null },
                    "lift_relocations": 1,
                    "tactile_obstacles": [
                        {
                            "id": 3,
                            "x_m": 0.1,
                            "y_m": 0.55,
                            "radius_m": 0.08,
                            "dir": "front",
                            "peak_mg": 540,
                            "created_mono_ms": 1000,
                            "expires_mono_ms": 91000,
                            "hits": 2
                        }
                    ],
                    "fusion": {
                        "live_tof_available": true,
                        "tracked_low_obstacles": 0,
                        "tactile_obstacles_count": 1
                    }
                },
                "console": {
                    "enabled": true,
                    "connected": true,
                    "session_ready": true,
                    "page": "face",
                    "backlight_pct": 85,
                    "imu_ok": true,
                    "lift_latched": lift_latched,
                    "lift_hold_active": lift_hold,
                    "lift_event_id": if lift_latched { json!(7) } else { Value::Null },
                    "lift_count": 1,
                    "bump_count": 2,
                    "bump_reflex_count": 1,
                    "surface": {
                        "surface": "rough",
                        "vib_rms_mg": 135,
                        "vib_ema_mg": 114.64,
                        "rough_streak_ms": 500,
                        "rough_transitions": 2,
                        "rough_active": true,
                        "age_ms": 120
                    },
                    "recent_events": [
                        {"seq": 9, "unix_s": 100, "mono_ms": 9000, "device_ms": 9000, "kind": "action", "detail": {"act": "pet", "accepted": true}},
                        {"seq": 8, "unix_s": 99, "mono_ms": 8000, "device_ms": 8000, "kind": "bump", "detail": {"dir": "front", "mg": 540, "reflex_triggered": true, "obstacle_marked": true}}
                    ]
                }
            }),
        )
    };
    let pose = json!({"x_m": 0.1, "y_m": 0.2, "heading_deg": 0.0});
    let (mut ws, server) = fixture(vec![
        // 1. get_vitals with latched lift + pet + bump + rough surface
        console_status(true, true, true),
        // 2. step while lift_latched -> vetoed with reason="lift_latched" (no POST /step)
        console_status(true, true, true),
        // 3. step while lift_hold_active (idle lift) -> vetoed with reason="lift_hold_active"
        console_status(false, true, true),
        // 4. set_console posts mood/pill/thought/gaze/voice to POST /console
        reply(
            "POST /console",
            json!({
                "enabled": true,
                "connected": true,
                "session_ready": true,
                "page": "thought",
                "backlight_pct": 90,
                "override": {"mood": "petted", "pill": "THANKS!", "txt": "That felt nice!", "gaze": [25, -10], "source": "llm", "expires_in_s": 45.0},
                "recent_events": [{"seq": 9, "kind": "action", "detail": {"act": "pet"}}]
            }),
        ),
        // 5. get_map_image surfaces pose_uncertain + tactile_obstacles in space JSON & PNG
        console_status(false, false, true),
        reply(
            "GET /map?cells=1",
            json!({
                "revision": 5,
                "pose": pose,
                "trail": [pose],
                "grid": {"cols": 4, "rows": 4, "min_x_m": -1.0, "min_y_m": -1.0, "cell_m": 0.5, "cells": "#..............?"},
                "landmarks": [],
                "tracked_low_obstacles": [],
                "tactile_obstacles": [{"id": 3, "x_m": 0.1, "y_m": 0.55, "radius_m": 0.08, "dir": "front", "peak_mg": 540, "hits": 2}],
                "pose_uncertain": true,
                "pose_uncertain_reason": "console_lift"
            }),
        ),
        reply(
            "GET /viewpoints",
            json!({"revision": 5, "pose": pose, "viewpoints": []}),
        ),
        reply("GET /lidar/sectors", json!({"sectors": []})),
        // 6. reset_map checks fresh idle GET /status, then posts POST /map/reset?keep_landmarks=1
        //    using moused's actual map_json_at response shape.
        console_status(false, false, true),
        reply(
            "POST /map/reset?keep_landmarks=1",
            json!({"ok": true, "revision": 6, "pose_uncertain": false}),
        ),
        // 7. N1: malformed or ok=false HTTP 200 reset response must NOT claim ok=true.
        console_status(false, false, true),
        reply("POST /map/reset?keep_landmarks=1", json!({})),
        console_status(false, false, true),
        reply(
            "POST /map/reset?keep_landmarks=1",
            json!({"ok": false, "error": "busy"}),
        ),
        // 8. B1: externally moving/roaming rover vetoes reset_map without posting /map/reset.
        reply(
            "GET /status",
            json!({
                "power": {"state": "discharging", "tether_state": "disconnected"},
                "hardware": {"camera": {"mount": "fixed"}},
                "motion": {"motion_enabled": true, "mode": "idle", "roam": {"active": true}}
            }),
        ),
        // 9. set_console when daemon lacks --console (404) returns ok:false cleanly.
        Reply {
            route: "POST /console",
            status: 404,
            seq: None,
            bytes: br#"{"error":"console not enabled"}"#.to_vec(),
        },
    ])
    .await;

    let vitals = call(&mut ws, "get_vitals", json!({})).await;
    assert_eq!(vitals["motion_armed"], false, "lift must disarm motion");
    assert_eq!(vitals["lift_latched"], true);
    assert_eq!(vitals["lift_event_id"], 7);
    assert_eq!(vitals["lift_hold_active"], true);
    assert_eq!(
        vitals["identity"]["console"],
        "Waveshare RP2040 1.69\" Touch LCD + IMU"
    );
    assert_eq!(vitals["console"]["surface"]["surface"], "rough");
    assert_eq!(vitals["console"]["surface"]["vib_ema_mg"], 114.6);
    assert_eq!(vitals["console"]["recent_events"][0]["act"], "pet");
    assert_eq!(vitals["console"]["recent_events"][1]["dir"], "front");
    assert_eq!(vitals["world"]["pose_uncertain"], true);
    assert_eq!(vitals["world"]["tactile_obstacles"][0]["peak_mg"], 540);
    assert!(
        vitals["world"]["tactile_obstacles"][0]
            .get("created_mono_ms")
            .is_none(),
        "compact world tactile_obstacles should trim verbose timestamps"
    );

    let veto_latched = call(
        &mut ws,
        "step",
        json!({"kind": "forward", "distance_m": 0.12}),
    )
    .await;
    assert_eq!(veto_latched["vetoed"], true);
    assert_eq!(veto_latched["reason"], "lift_latched");
    assert_eq!(veto_latched["lift_event_id"], 7);

    let veto_hold = call(
        &mut ws,
        "step",
        json!({"kind": "forward", "distance_m": 0.12}),
    )
    .await;
    assert_eq!(veto_hold["vetoed"], true);
    assert_eq!(veto_hold["reason"], "lift_hold_active");

    let cons = call(
        &mut ws,
        "set_console",
        json!({
            "mood": "petted",
            "pill": "thanks!",
            "thought": "That felt nice!",
            "gaze": [25, -10],
            "page": "thought",
            "voice": "happy",
            "bl": 90,
            "ttl_s": 45.0
        }),
    )
    .await;
    assert_eq!(cons["ok"], true, "{cons}");
    assert_eq!(cons["page"], "thought");
    assert_eq!(cons["override"]["mood"], "petted");
    assert!(
        cons.get("recent_events").is_none(),
        "set_console reply must stay compact without echoing recent_events"
    );

    let map_img = call(&mut ws, "get_map_image", json!({})).await;
    assert_eq!(map_img["space"]["pose_uncertain"], true);
    assert_eq!(map_img["space"]["pose_uncertain_reason"], "console_lift");
    assert_eq!(map_img["space"]["tactile_obstacles"][0]["id"], 3);
    assert_eq!(map_img["space"]["tactile_obstacles"][0]["dir"], "front");
    assert!(
        map_img["body"]["world"].get("tactile_obstacles").is_none(),
        "B2: tactile_obstacles must not be duplicated in body.world when already in space"
    );

    let reset = call(&mut ws, "reset_map", json!({})).await;
    assert_eq!(reset["ok"], true, "{reset}");
    assert_eq!(reset["keep_landmarks"], true);
    assert_eq!(reset["revision"], 6);
    assert_eq!(reset["pose_uncertain"], false);

    // N1: Empty `{}` and `{"ok":false}` HTTP 200 reset replies must fail closed.
    let reset_empty = call(&mut ws, "reset_map", json!({})).await;
    assert_eq!(reset_empty["ok"], false, "{reset_empty}");
    let reset_busy = call(&mut ws, "reset_map", json!({})).await;
    assert_eq!(reset_busy["ok"], false, "{reset_busy}");
    assert_eq!(reset_busy["error"], "busy");

    // B1: Externally roaming rover vetoes reset_map cleanly without issuing POST /map/reset.
    let reset_roam = call(&mut ws, "reset_map", json!({})).await;
    assert_eq!(reset_roam["vetoed"], true);
    assert_eq!(reset_roam["reason"], "motion_busy");

    // B1: Explicitly attempting keep_landmarks=false is refused.
    let reset_drop = call(&mut ws, "reset_map", json!({"keep_landmarks": false})).await;
    assert_eq!(reset_drop["vetoed"], true);
    assert_eq!(reset_drop["reason"], "landmarks_protected");

    let missing = call(&mut ws, "set_console", json!({"voice": "squeak"})).await;
    assert_eq!(missing["ok"], false);
    assert!(
        missing["error"].as_str().unwrap().contains("404"),
        "expected HTTP 404 console error, got {missing}"
    );

    // N4: Non-ASCII text is rejected before dispatch (no extra HTTP call).
    let non_ascii = call(
        &mut ws,
        "set_console",
        json!({"clear": true, "thought": "爱你", "speak": "你好"}),
    )
    .await;
    assert_eq!(non_ascii["ok"], false);
    assert!(non_ascii["error"].as_str().unwrap().contains("ASCII"));

    // B1: Disarmed live workspace must veto reset_map without sending any HTTP request.
    ws.allow_motion = false;
    let reset_disarmed = call(&mut ws, "reset_map", json!({})).await;
    assert_eq!(reset_disarmed["vetoed"], true);
    assert_eq!(reset_disarmed["reason"], "motion_disabled");

    let posted = server.await.unwrap();
    assert_eq!(posted.len(), 5);
    assert_eq!(posted[0]["source"], "llm");
    assert_eq!(posted[0]["mood"], "petted");
    assert_eq!(posted[0]["pill"], "THANKS!");
    assert_eq!(posted[0]["thought"], "That felt nice!");
    assert_eq!(posted[0]["voice"], "happy");
    assert_eq!(posted[1], json!({}));
    assert_eq!(posted[2], json!({}));
    assert_eq!(posted[3], json!({}));
    assert_eq!(posted[4]["voice"], "squeak");
}

#[tokio::test]
async fn survey_pivot_rechecks_lift_state_between_legs() {
    // Q2: A 180° survey turn splits into two 90° legs. If lift_latched flips true after
    // leg 1 completes, leg 2 MUST be vetoed with reason="lift_latched" before POST /step.
    let status_idle = |latched: bool| {
        reply(
            "GET /status",
            json!({
                "power": {"state": "discharging", "tether_state": "disconnected"},
                "hardware": {"camera": {"mount": "fixed"}},
                "motion": {
                    "motion_enabled": true,
                    "mode": "idle",
                    "lift_latched": latched,
                    "lift_event_id": if latched { json!(5) } else { Value::Null },
                    "lidar": {"forward_clearance_m": 0.9}
                },
                "console": {
                    "enabled": true,
                    "connected": true,
                    "lift_latched": latched,
                    "lift_event_id": if latched { json!(5) } else { Value::Null }
                }
            }),
        )
    };
    let (mut ws, server) = fixture(vec![
        // Leg 1 preflight -> ok
        status_idle(false),
        // Leg 1 POST /step -> accepted & settled
        Reply {
            status: 202,
            ..reply("POST /step", json!({"ok": true, "step_id": 11}))
        },
        reply(
            "GET /motion",
            json!({"mode": "idle", "last_step": {"step_id": 11, "stop_reason": "target_reached", "settled_at_rest": true, "gyro_deg": 90.0}}),
        ),
        // Leg 2 preflight -> lift_latched became true! Must NOT POST /step for leg 2!
        status_idle(true),
    ])
    .await;

    let veto = ws
        .execute_survey_pivot_delta(
            180.0,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(veto.as_deref(), Some("lift_latched"));
    let posted = server.await.unwrap();
    assert_eq!(posted.len(), 1, "only leg 1 should POST /step: {posted:?}");
}

#[tokio::test]
async fn dense_get_map_image_plus_get_vitals_batch_survives_engine_fitting_without_truncation() {
    // B2: Real two-tool (get_map_image + get_vitals) harness turn under 16,384 B output_bytes
    // with 16 tactile bumps, 3 viewpoints, 32 trail points, and rich console/host telemetry.
    // Verify the model receives complete structured map JSON (NOT context_truncated!).
    use playtime_core::{CommonLimits, RunMode, Sha256Digest, StopReason};
    use playtime_engine::{
        ModelResponse, ToolPolicy,
        chat::ConversationConfig,
        compaction::CompactionSettings,
        execution::{ExecutionConfig, ToolProfile},
    };
    use playtime_harness::Session;
    use std::collections::VecDeque;

    struct Scripted {
        replies: VecDeque<ModelResponse>,
        seen: Vec<playtime_engine::ModelRequest>,
    }
    #[async_trait::async_trait]
    impl crate::runtime::Effects for Scripted {
        async fn execute(
            &mut self,
            effect: &Effect,
            _deadline: Instant,
            _cancel: CancellationToken,
            _chunks: mpsc::Sender<Value>,
        ) -> Outcome {
            let EffectKind::Model(req) = &effect.kind else {
                return Outcome::Failed("unexpected effect".into());
            };
            self.seen.push(req.clone());
            let response = self.replies.pop_front().expect("reply");
            let finish = if response.message["tool_calls"]
                .as_array()
                .is_some_and(|c| !c.is_empty())
            {
                "tool_calls"
            } else {
                "stop"
            };
            Outcome::ModelCompleted {
                response,
                finish_reason: finish.into(),
            }
        }
        async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
            vec![]
        }
    }

    let bumps: Vec<Value> = (1..=16)
        .map(|i| {
            json!({
                "id": i,
                "x_m": 0.05 * i as f64,
                "y_m": 0.30,
                "radius_m": 0.08,
                "dir": "front",
                "peak_mg": 480 + i * 10,
                "created_mono_ms": 1000 * i,
                "expires_mono_ms": 91000 + 1000 * i,
                "hits": 2
            })
        })
        .collect();
    let trail: Vec<Value> = (0..32)
        .map(|i| json!({"x_m": 0.02 * i as f64, "y_m": 0.01 * i as f64, "heading_deg": 5.0 * i as f64}))
        .collect();
    let rich_status = || {
        reply(
            "GET /status",
            json!({
                "uptime_s": 900.0,
                "sensor_rig": "centered",
                "hardware": {
                    "camera": {"mount": "fixed", "source": "rpicam", "horizontal_fov_deg": 102.0, "projection_calibrated": true},
                    "front_depth": {"enabled": true, "calibration": "mouse_r06_3p5_v1"},
                    "rear_depth": {"enabled": true, "calibration": "mouse_r02_rear_15_v1"}
                },
                "host": {"cpu_usage_ratio": 0.25, "cpu_temp_c": 52.0, "cpu_freq_mhz": 1800.0, "cpu_governor": "ondemand", "cpu_cores": 4, "mem_used_bytes": 500_000_000u64, "mem_total_bytes": 4_000_000_000u64},
                "power": {"v_volts": 11.9, "state": "discharging", "tether_state": "disconnected", "level": "ok", "soc_pct": 80.0},
                "motion": {"motion_enabled": true, "mode": "idle", "lidar": {"forward_clearance_m": 0.88}},
                "world": {
                    "revision": 12,
                    "map_epoch": 3,
                    "pose": {"x_m": 0.62, "y_m": 0.31, "heading_deg": 155.0},
                    "pose_uncertain": true,
                    "pose_uncertain_reason": "console_lift",
                    "tactile_obstacles": bumps,
                    "fusion": {"live_tof_available": true, "tracked_low_obstacles": 1, "tactile_obstacles_count": 16}
                },
                "console": {
                    "enabled": true, "connected": true, "session_ready": true, "page": "face", "backlight_pct": 85,
                    "lift_latched": false, "lift_hold_active": false, "bump_count": 16,
                    "surface": {"surface": "rough", "vib_rms_mg": 140, "vib_ema_mg": 120.5, "rough_active": true, "rough_transitions": 4, "age_ms": 100},
                    "recent_events": [
                        {"seq": 20, "kind": "action", "detail": {"act": "pet", "accepted": true}},
                        {"seq": 19, "kind": "bump", "detail": {"dir": "front", "mg": 640, "reflex_triggered": true, "obstacle_marked": true}}
                    ]
                }
            }),
        )
    };
    let pose = json!({"x_m": 0.62, "y_m": 0.31, "heading_deg": 155.0});
    let (mut ws, server) = fixture(vec![
        // check_ready
        rich_status(),
        // get_map_image
        rich_status(),
        reply(
            "GET /map?cells=1",
            json!({
                "revision": 12, "pose": pose, "trail": trail,
                "grid": {"cols": 4, "rows": 4, "min_x_m": -1.0, "min_y_m": -1.0, "cell_m": 0.5, "cells": "#..............?"},
                "landmarks": [],
                "tracked_low_obstacles": [{"id": 1, "x_m": 0.2, "y_m": 0.4, "z_m": 0.06, "radius_m": 0.09, "state": "observed", "hits": 5}],
                "tactile_obstacles": bumps,
                "pose_uncertain": true,
                "pose_uncertain_reason": "console_lift"
            }),
        ),
        reply(
            "GET /viewpoints",
            json!({
                "revision": 12, "pose": pose,
                "viewpoints": [
                    {"id": "A", "pose": {"x_m": 0.8, "y_m": 0.4, "heading_deg": 90.0}, "path_world": [[0.62, 0.31], [0.8, 0.4]], "predicted_unknown_m2": 0.5},
                    {"id": "B", "pose": {"x_m": 0.4, "y_m": 0.5, "heading_deg": 45.0}, "path_world": [[0.62, 0.31], [0.4, 0.5]], "predicted_unknown_m2": 0.4},
                    {"id": "C", "pose": {"x_m": 0.5, "y_m": 0.1, "heading_deg": 180.0}, "path_world": [[0.62, 0.31], [0.5, 0.1]], "predicted_unknown_m2": 0.3}
                ]
            }),
        ),
        reply("GET /lidar/sectors", json!({"scan_age_ms": 15, "sectors": []})),
        // get_vitals (2nd tool in the same batch!)
        rich_status(),
    ])
    .await;

    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-b2-batch-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    let session_dir = dir.join("session");
    ws.notes_path = dir.join("mouse-notes.md");
    let config = ConversationConfig {
        schema_version: 2,
        model: Sha256Digest::new("1".repeat(64)).unwrap(),
        workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
        instructions: crate::prompt::AgentPrompt::Playtime.mouse_instructions(),
        inventory: ws.inventory(),
        mode: RunMode::Simulation,
        execution: ExecutionConfig {
            tool_profile: ToolProfile::MouseV1,
            tool_policy: ToolPolicy::Simulation,
            sampling_seed: 42,
            limits: CommonLimits {
                wall_seconds: 120.try_into().unwrap(),
                generated_tokens: 4096.try_into().unwrap(),
                tokens_per_call: 1024.try_into().unwrap(),
                context_tokens: 65536.try_into().unwrap(),
                model_seconds: 60.try_into().unwrap(),
                command_seconds: 30.try_into().unwrap(),
                output_bytes: 16384.try_into().unwrap(),
                log_bytes: (4 * 1024 * 1024).try_into().unwrap(),
            },
            workshop: None,
            scratchpad: false,
        },
        compaction: CompactionSettings {
            allow_finish_run: false,
            summary_tokens: 1024.try_into().unwrap(),
            ..Default::default()
        },
    };
    let session = Session::create(&session_dir, config).unwrap();
    let ws = Arc::new(Mutex::new(ws));
    let effects = Arc::new(Mutex::new(MouseEffects {
        inner: Scripted {
            replies: VecDeque::from([
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"function": {"name": "get_map_image", "arguments": {}}},
                            {"function": {"name": "get_vitals", "arguments": {}}}
                        ]
                    }),
                    done: true,
                    generated_tokens: Some(25),
                    prompt_tokens: Some(4000),
                },
                ModelResponse {
                    message: json!({"role": "assistant", "content": "Checked map and vitals."}),
                    done: true,
                    generated_tokens: Some(12),
                    prompt_tokens: Some(7000),
                },
            ]),
            seen: Vec::new(),
        },
        workspace: ws,
    }));
    let (tx, _rx) = crate::runtime::events();
    let done = crate::runtime::run_turn(
        session,
        "Inspect map and vitals.".into(),
        effects.clone(),
        tx,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(done.result.reason, StopReason::AgentFinished);

    let guard = effects.lock().await;
    let req2 = &guard.inner.seen[1];
    let map_msg = req2
        .messages
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_name"] == "get_map_image")
        .expect("get_map_image tool message in model request");
    let map_text = map_msg["content"][0]["text"]
        .as_str()
        .expect("map text part");
    let map_json: Value = serde_json::from_str(map_text).expect("valid map JSON");
    assert!(
        map_json.get("context_truncated").is_none(),
        "get_map_image MUST NOT be replaced by context_truncated: {map_text}"
    );
    assert_eq!(map_json["space"]["revision"], 12);
    assert_eq!(map_json["space"]["pose_uncertain"], true);
    assert_eq!(map_json["space"]["viewpoints"].as_array().unwrap().len(), 3);
    assert_eq!(map_msg["content"][1]["type"], "image");

    let vitals_msg = req2
        .messages
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_name"] == "get_vitals")
        .expect("get_vitals tool message");
    let vitals_json: Value = serde_json::from_str(vitals_msg["content"].as_str().unwrap()).unwrap();
    assert!(vitals_json.get("context_truncated").is_none());
    // N3: Newest 12 tactile obstacles (IDs 16 down to 5) survive, not oldest 1..12!
    let t_obs = vitals_json["world"]["tactile_obstacles"]
        .as_array()
        .unwrap();
    assert_eq!(t_obs.len(), 12);
    assert_eq!(t_obs[0]["id"], 16);
    assert_eq!(t_obs[11]["id"], 5);
    assert_eq!(vitals_json["world"]["more_tactile_obstacles"], 4);

    let _ = fs::remove_dir_all(&dir);
    server.await.unwrap();
}

#[tokio::test]
async fn console_canvas_concurrent_nonblocking_orientation_honest_terminal_survey_and_mirror() {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let dir = std::env::temp_dir().join(format!(
        "playtime-mouse-console-canvas-http-{}",
        playtime_local::Token::generate().unwrap().expose()
    ));
    fs::create_dir_all(&dir).unwrap();
    let scratch = crate::scratchpad::Scratchpad::open(crate::scratchpad::ScratchpadConfig::new(
        dir.join("scratch"),
        None,
    ))
    .unwrap();

    // Synthesize a 48x32 multi-color PNG sketch in /scratch.
    let mut rgb = vec![0u8; 48 * 32 * 3];
    for y in 0..32 {
        for x in 0..48 {
            let c = if (x / 16 + y / 16) % 2 == 0 {
                [230u8, 80, 50]
            } else {
                [50u8, 190, 240]
            };
            let o = (y * 48 + x) * 3;
            rgb[o..o + 3].copy_from_slice(&c);
        }
    }
    let mut png = Vec::new();
    {
        use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
        PngEncoder::new(std::io::Cursor::new(&mut png))
            .write_image(&rgb, 48, 32, ColorType::Rgb8.into())
            .unwrap();
    }
    fs::write(scratch.work_dir().join("room_art.png"), &png).unwrap();

    // Real asymmetric 12x12 occupancy grid ('#' walls on north & east, '.' floor inside).
    let mut grid_cells = String::with_capacity(144);
    for r in 0..12 {
        for c in 0..12 {
            if r == 11 || c == 11 {
                grid_cells.push('#');
            } else if r == 0 || c == 0 {
                grid_cells.push('?');
            } else {
                grid_cells.push('.');
            }
        }
    }

    #[derive(Clone)]
    struct MockState {
        heading_deg: Arc<std::sync::Mutex<f64>>,
        clearance_m: Arc<std::sync::Mutex<f64>>,
        canvas_capable: Arc<AtomicBool>,
        console_delay_ms: Arc<AtomicU64>,
        map_delay_ms: Arc<AtomicU64>,
        console_503: Arc<AtomicBool>,
        goto_truncated: Arc<AtomicBool>,
        step_seq: Arc<AtomicU64>,
        last_step_id: Arc<AtomicU64>,
        last_move_spec: Arc<std::sync::Mutex<String>>,
        stop_count: Arc<AtomicU64>,
        req_order: Arc<std::sync::Mutex<Vec<String>>>,
        console_posts: Arc<std::sync::Mutex<Vec<Value>>>,
        grid_cells: Arc<String>,
        snap_seq: Arc<AtomicU64>,
    }

    let state = MockState {
        heading_deg: Arc::new(std::sync::Mutex::new(0.0)),
        clearance_m: Arc::new(std::sync::Mutex::new(1.80)),
        canvas_capable: Arc::new(AtomicBool::new(true)),
        console_delay_ms: Arc::new(AtomicU64::new(0)),
        map_delay_ms: Arc::new(AtomicU64::new(0)),
        console_503: Arc::new(AtomicBool::new(false)),
        goto_truncated: Arc::new(AtomicBool::new(false)),
        step_seq: Arc::new(AtomicU64::new(20)),
        last_step_id: Arc::new(AtomicU64::new(0)),
        last_move_spec: Arc::new(std::sync::Mutex::new(String::new())),
        stop_count: Arc::new(AtomicU64::new(0)),
        req_order: Arc::new(std::sync::Mutex::new(Vec::new())),
        console_posts: Arc::new(std::sync::Mutex::new(Vec::new())),
        grid_cells: Arc::new(grid_cells),
        snap_seq: Arc::new(AtomicU64::new(1)),
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let srv_state = state.clone();
    let srv_cancel = CancellationToken::new();
    let srv_cancel_bg = srv_cancel.clone();
    let server = tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                _ = srv_cancel_bg.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((stream, _)) = accept_res else {
                break;
            };
            let st = srv_state.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                if reader.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                if len > 0 && reader.read_exact(&mut body).await.is_err() {
                    return;
                }
                st.req_order
                    .lock()
                    .unwrap()
                    .push(format!("{method} {path}"));
                let hdg = *st.heading_deg.lock().unwrap();
                let clr = *st.clearance_m.lock().unwrap();

                let (status_code, extra_hdr, resp_bytes): (u16, String, Vec<u8>) = match (
                    method.as_str(),
                    path.as_str(),
                ) {
                    ("GET", "/status") => {
                        let cap = st.canvas_capable.load(Ordering::Relaxed);
                        let v = json!({
                            "power": {"v_volts": 12.0, "level": "ok", "state": "discharging", "tether_state": "disconnected", "tether_source": "operator"},
                            "hardware": {"camera": {"mount": "fixed"}},
                            "motion": {"mode": "idle", "motion_enabled": true, "lidar": {"forward_clearance_m": clr, "forward_coverage_ok": true, "reflex_veto": false}},
                            "console": {"enabled": true, "connected": true, "session_ready": true, "canvas_capable": cap, "page": "face", "backlight_pct": 85},
                            "world": {"map_epoch": 1, "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": hdg}}
                        });
                        (200, String::new(), v.to_string().into_bytes())
                    }
                    ("GET", "/map?cells=1") => {
                        let d = st.map_delay_ms.load(Ordering::Relaxed);
                        if d > 0 {
                            tokio::time::sleep(Duration::from_millis(d)).await;
                        }
                        let v = json!({
                            "revision": 5,
                            "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": hdg},
                            "grid": {"min_x_m": -0.6, "min_y_m": -0.6, "cell_m": 0.1, "cols": 12, "rows": 12, "cells": *st.grid_cells},
                            "trail": [{"x_m": 0.0, "y_m": 0.0, "heading_deg": hdg}],
                            "landmarks": []
                        });
                        (200, String::new(), v.to_string().into_bytes())
                    }
                    ("GET", "/viewpoints") => {
                        let v = json!({
                            "revision": 5,
                            "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": hdg},
                            "viewpoints": []
                        });
                        (200, String::new(), v.to_string().into_bytes())
                    }
                    ("POST", "/goto") => {
                        let sid = st.step_seq.fetch_add(1, Ordering::Relaxed) + 1;
                        st.last_step_id.store(sid, Ordering::Relaxed);
                        let mv = "path:0.800,0.000";
                        *st.last_move_spec.lock().unwrap() = mv.to_owned();
                        let trunc = st.goto_truncated.load(Ordering::Relaxed);
                        let v = json!({
                            "ok": true,
                            "step_id": sid,
                            "move": mv,
                            "plan": {
                                "truncated": trunc,
                                "move_spec": mv,
                                "world_waypoints": [[0.0, 0.0], [0.8, 0.0]]
                            }
                        });
                        (202, String::new(), v.to_string().into_bytes())
                    }
                    ("POST", "/step") => {
                        let req_v: Value = serde_json::from_slice(&body).unwrap_or_default();
                        let mv = req_v["move"].as_str().unwrap_or("pivot:0.0").to_owned();
                        if let Some(rest) = mv.strip_prefix("pivot:")
                            && let Ok(delta) = rest.parse::<f64>()
                        {
                            let mut hg = st.heading_deg.lock().unwrap();
                            *hg = (*hg + delta).rem_euclid(360.0);
                        }
                        let sid = st.step_seq.fetch_add(1, Ordering::Relaxed) + 1;
                        st.last_step_id.store(sid, Ordering::Relaxed);
                        *st.last_move_spec.lock().unwrap() = mv.clone();
                        let v = json!({"ok": true, "step_id": sid, "move": mv});
                        (202, String::new(), v.to_string().into_bytes())
                    }
                    ("POST", "/roam") => {
                        let v = json!({"ok": true, "roam_id": 77, "roam": {"id": 77, "active": true, "mode": "cruise"}});
                        (202, String::new(), v.to_string().into_bytes())
                    }
                    ("GET", "/motion") => {
                        let sid = st.last_step_id.load(Ordering::Relaxed);
                        let mv = st.last_move_spec.lock().unwrap().clone();
                        let v = json!({
                            "mode": "idle",
                            "lidar": {"forward_clearance_m": clr, "reflex_veto": false},
                            "roam": {"id": 77, "active": false, "mode": "cruise", "elapsed_s": 0.4, "distance_m": 0.05, "last_stop_reason": "tether_blocked"},
                            "last_step": {
                                "step_id": sid,
                                "move_spec": mv,
                                "stop_reason": "target_reached",
                                "settled_at_rest": true,
                                "travel_cm": 80.0,
                                "gyro_deg": 0.0
                            }
                        });
                        (200, String::new(), v.to_string().into_bytes())
                    }
                    ("GET", "/snapshot.jpg") => {
                        let seq = st.snap_seq.fetch_add(1, Ordering::Relaxed);
                        let bytes = vec![
                            255, 216, 255, 192, 0, 11, 8, 0, 48, 0, 64, 1, 1, 17, 0, 255, 217,
                        ];
                        (200, format!("X-Frame-Seq: {seq}\r\n"), bytes)
                    }
                    ("POST", "/oled") | ("POST", "/led") => (
                        200,
                        String::new(),
                        json!({"ok": true}).to_string().into_bytes(),
                    ),
                    ("POST", "/stop") => {
                        st.stop_count.fetch_add(1, Ordering::Relaxed);
                        (
                            200,
                            String::new(),
                            json!({"ok": true}).to_string().into_bytes(),
                        )
                    }
                    ("POST", "/console") => {
                        let d = st.console_delay_ms.load(Ordering::Relaxed);
                        if d > 0 {
                            tokio::time::sleep(Duration::from_millis(d)).await;
                        }
                        if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                            st.console_posts.lock().unwrap().push(v);
                        }
                        if st.console_503.load(Ordering::Relaxed) {
                            (
                                503,
                                String::new(),
                                json!({"error": "console busy"}).to_string().into_bytes(),
                            )
                        } else {
                            let v = json!({
                                "ok": true,
                                "connected": true,
                                "session_ready": true,
                                "canvas_capable": true,
                                "page": "canvas",
                                "backlight_pct": 85,
                                "canvas": {"id": 1, "title": "OK", "subtitle": "OK", "source": "llm", "show": true, "ack_ok": true}
                            });
                            (200, String::new(), v.to_string().into_bytes())
                        }
                    }
                    _ => (404, String::new(), b"{}".to_vec()),
                };
                let headers = format!(
                    "HTTP/1.1 {status_code} Response\r\nContent-Length: {}\r\n{extra_hdr}Connection: close\r\n\r\n",
                    resp_bytes.len()
                );
                let _ = reader.write_all(headers.as_bytes()).await;
                let _ = reader.write_all(&resp_bytes).await;
            });
        }
    });

    let mut ws = MouseWorkspace::open(
        MouseTarget::Live { base_url },
        true,
        dir.join("mouse-notes.md"),
    )
    .unwrap()
    .with_scratchpad(Some(scratch));

    let dl = Instant::now() + Duration::from_secs(10);
    ws.check_ready(dl, CancellationToken::new()).await.unwrap();
    assert!(ws.console_canvas_ready());

    // Fetch real asymmetric map so last_scene caches valid '#' walls (N4).
    let _ = ws.get_scene(dl, CancellationToken::new()).await.unwrap();

    // Helper: decode PackBits RLE canvas to 104x104 nibble indices.
    let decode_rle = |cv: &Value| -> Vec<u8> {
        let rle = base64::engine::general_purpose::STANDARD
            .decode(cv["pixels_rle_b64"].as_str().unwrap())
            .unwrap();
        let mut packed = Vec::with_capacity(5408);
        let mut i = 0usize;
        while i < rle.len() {
            let hdr = rle[i];
            i += 1;
            if hdr == 0x80 {
                continue;
            } else if hdr < 0x80 {
                let n = hdr as usize + 1;
                packed.extend_from_slice(&rle[i..i + n]);
                i += n;
            } else {
                let n = 257 - hdr as usize;
                let v = rle[i];
                i += 1;
                packed.resize(packed.len() + n, v);
            }
        }
        assert_eq!(packed.len(), 5408);
        let mut px = Vec::with_capacity(104 * 104);
        for b in packed {
            px.push(b >> 4);
            px.push(b & 0x0F);
        }
        px
    };

    // B1: Delayed /console (650 ms), /map (650 ms), AND slow arena bridge /status (650 ms)
    // MUST NOT interrupt a tight 350 ms goto or trigger an unsolicited /stop!
    let slow_arena_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_arena_addr = slow_arena_listener.local_addr().unwrap();
    let slow_arena_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut s, _)) = slow_arena_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(650)).await;
                let body = r#"{"available":true,"enabled":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    ws = ws
        .with_arena_camera(ArenaCameraSource::BridgeUrl(format!(
            "http://{slow_arena_addr}"
        )))
        .unwrap();
    state.console_delay_ms.store(650, Ordering::Relaxed);
    state.map_delay_ms.store(650, Ordering::Relaxed);
    let tight_dl = Instant::now() + Duration::from_millis(350);
    let fast_g = ws
        .execute_tool(
            &ToolRequest {
                name: "goto".into(),
                arguments: json!({"x_m": 0.8, "y_m": 0.0}),
            },
            tight_dl,
            CancellationToken::new(),
        )
        .await;
    let Outcome::Tool(fast_g_val) = fast_g else {
        panic!("expected Tool outcome");
    };
    assert_eq!(
        fast_g_val["ok"], true,
        "B1: slow console/arena bridge must not break tight goto: {fast_g_val}"
    );
    assert_eq!(
        state.stop_count.load(Ordering::Relaxed),
        0,
        "B1: must not issue /stop"
    );
    slow_arena_task.abort();
    ws = ws.with_arena_camera(ArenaCameraSource::Disabled).unwrap();

    // Reset delays for deterministic pixel & semantic assertions.
    state.console_delay_ms.store(0, Ordering::Relaxed);
    state.map_delay_ms.store(0, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(700)).await;
    state.console_posts.lock().unwrap().clear();

    // B3 + N4: Eastbound goto at heading 0 deg vs 90 deg -> real walls present & goal rotates!
    *state.heading_deg.lock().unwrap() = 0.0;
    let g0 = call(&mut ws, "goto", json!({"x_m": 0.8, "y_m": 0.0})).await;
    assert_eq!(g0["ok"], true);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let cv_north = state.console_posts.lock().unwrap().last().unwrap()["canvas"].clone();
    let px_north = decode_rle(&cv_north);
    assert!(
        px_north.contains(&3),
        "N4: real '#' occupancy walls (COL_WALL=3) must render"
    );
    assert_eq!(cv_north["title"], "GOTO ARRIVED");

    state.console_posts.lock().unwrap().clear();
    *state.heading_deg.lock().unwrap() = 90.0;
    let g90 = call(&mut ws, "goto", json!({"x_m": 0.8, "y_m": 0.0})).await;
    assert_eq!(g90["ok"], true);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let cv_east = state.console_posts.lock().unwrap().last().unwrap()["canvas"].clone();
    let px_east = decode_rle(&cv_east);
    assert_ne!(
        px_north, px_east,
        "B3: same eastbound route must render differently at 0 deg vs 90 deg heading"
    );

    // B4: Truncated goto MUST emit LEG DONE / PARTIAL ROUTE (never ARRIVED / 0.00M REMAINING)!
    state.console_posts.lock().unwrap().clear();
    state.goto_truncated.store(true, Ordering::Relaxed);
    let gt = call(&mut ws, "goto", json!({"x_m": 0.8, "y_m": 0.0})).await;
    assert_eq!(gt["partial_segment"], true);
    assert_eq!(gt["destination_reached"], false);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let cv_trunc = state.console_posts.lock().unwrap().last().unwrap()["canvas"].clone();
    assert_eq!(cv_trunc["title"], "GOTO LEG DONE");
    assert_eq!(cv_trunc["subtitle"], "PARTIAL ROUTE");
    state.goto_truncated.store(false, Ordering::Relaxed);

    // B4: Unsuccessful drive_around (tether_blocked) MUST emit STOPPED / TETHER BLOCKED (never DONE)!
    state.console_posts.lock().unwrap().clear();
    let dr = call(
        &mut ws,
        "drive_around",
        json!({"mode": "cruise", "duration_s": 5}),
    )
    .await;
    assert_eq!(dr["ok"], false);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let cv_roam = state.console_posts.lock().unwrap().last().unwrap()["canvas"].clone();
    assert_eq!(cv_roam["title"], "CRUISE STOPPED");
    assert_eq!(cv_roam["subtitle"], "TETHER BLOCKED");

    // B5: Survey final frame uses post-return /status clearance (0.20 m), NOT stale stop clearance (1.80 m)!
    state.console_posts.lock().unwrap().clear();
    *state.heading_deg.lock().unwrap() = 0.0;
    *state.clearance_m.lock().unwrap() = 0.20;
    let sv = call(
        &mut ws,
        "survey_from_here",
        json!({"angles_deg": [0, 90], "include_depth": false, "return_to_start": true}),
    )
    .await;
    assert_eq!(sv["ok"], true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cv_sv = state.console_posts.lock().unwrap().last().unwrap()["canvas"].clone();
    assert!(
        cv_sv["subtitle"].as_str().unwrap().contains("CLR 0.20M"),
        "B5: final survey frame must reflect live post-return clearance: {cv_sv}"
    );
    let px_sv = decode_rle(&cv_sv);
    assert!(
        px_sv.contains(&3) && px_sv.contains(&5),
        "N4: survey must draw walls & green recorded spokes"
    );

    // N1: set_display(bitmap_file + led_head) prioritizes OLED+LED BEFORE optional mirror
    // and reports console_mirrored=false on HTTP 503!
    state.req_order.lock().unwrap().clear();
    state.console_503.store(true, Ordering::Relaxed);
    let sd = call(
        &mut ws,
        "set_display",
        json!({"bitmap_file": "room_art.png", "led_head": 128}),
    )
    .await;
    assert_eq!(sd["ok"], true);
    assert_eq!(
        sd["console_mirrored"], false,
        "N1: 503 mirror must report false: {sd}"
    );
    let order = state.req_order.lock().unwrap().clone();
    let led_idx = order.iter().position(|r| r == "POST /led").unwrap();
    let con_idx = order.iter().position(|r| r == "POST /console").unwrap();
    assert!(
        led_idx < con_idx,
        "N1: requested LED must execute before optional console mirror: {order:?}"
    );
    state.console_503.store(false, Ordering::Relaxed);

    // N2: check_ready honors canvas_capable true -> false transition!
    state.canvas_capable.store(false, Ordering::Relaxed);
    ws.check_ready(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        !ws.console_canvas_ready(),
        "N2: true -> false transition must clear capability"
    );

    srv_cancel.cancel();
    let _ = server.await;
    let _ = fs::remove_dir_all(&dir);
}
