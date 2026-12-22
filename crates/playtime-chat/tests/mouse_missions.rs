#[path = "../examples/mouse_missions/run.rs"]
mod missions;

#[tokio::test]
async fn scripted_sim_mission() -> playtime_chat::Result<()> {
    let dir = std::env::temp_dir().join(format!("playtime-mouse-missions-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let result = missions::run(Some(&dir)).await;
    let replay = std::fs::read_to_string(dir.join("replay.html"));
    std::fs::remove_dir_all(dir)?;
    let report = result?;
    assert_eq!(report["passed"], report["total"]);
    let html = replay?;
    assert_eq!(html.matches("data:image/png;base64,").count(), 13);
    let actions = report["actions"].as_array().unwrap();
    let floor = actions
        .iter()
        .find(|a| a["tool"] == "panorama" && a["arguments"]["tilt_deg"] == -20.)
        .unwrap();
    assert_eq!(
        floor["arguments"]["angles_deg"],
        serde_json::json!([0, 60, 90])
    );
    assert_eq!(floor["result"]["frames"][2]["pan_deg"], 90.);
    assert_eq!(actions[3]["result"]["reason"], "visual_obstacle");
    assert_eq!(
        report["control"]["result"]["reason"],
        "visual_inspection_required"
    );
    assert!(
        actions
            .iter()
            .all(|a| a["result"]["reason"] != "simulated_contact")
    );
    assert!(!html.contains("__MOUSE_DATA__"));
    Ok(())
}
