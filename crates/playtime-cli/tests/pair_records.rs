use std::{fs, path::PathBuf, process::Command};

use playtime_storage::fixture;
use serde_json::Value;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "playtime-cli-pair-records-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cli_exports_pair_records_offline_without_service() {
    let dir = temp_dir("offline");
    let archive = dir.join("run-two-session-fixture");
    let out_dir = dir.join("out");
    fixture::write_two_session(&archive).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_playtime"))
        .args([
            "--format",
            "json",
            "pair-records",
            archive.to_str().unwrap(),
            "--out-dir",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["kind"], "result");
    assert_eq!(envelope["data"]["schema"], "pair-record-v1");
    assert_eq!(envelope["data"]["source_kind"], "archive");
    assert_eq!(envelope["data"]["pairs_count"], 2);

    let pairs_path = out_dir.join("run-two-session-fixture.pairs.jsonl");
    let messages_path = out_dir.join("run-two-session-fixture.messages.jsonl");
    let stats_path = out_dir.join("run-two-session-fixture.stats.json");
    assert!(pairs_path.is_file());
    assert!(messages_path.is_file());
    assert!(stats_path.is_file());

    let pairs: Vec<Value> = fs::read_to_string(&pairs_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0]["kind"], "restart");
    assert_eq!(pairs[0]["source"]["agent"], "memento_turns_v1");
    assert_eq!(pairs[1]["index"], 2);

    // Non-archive / non-session path fails with exit code 5 (not_found).
    let missing = Command::new(env!("CARGO_BIN_EXE_playtime"))
        .args([
            "pair-records",
            dir.to_str().unwrap(),
            "--out-dir",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(5));

    let _ = fs::remove_dir_all(&dir);
}
