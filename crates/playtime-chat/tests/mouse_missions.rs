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
    assert_eq!(html.matches("data:image/png;base64,").count(), 9);
    assert!(!html.contains("__MOUSE_DATA__"));
    Ok(())
}
