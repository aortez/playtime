//! End-to-end Lead + multi-helper orchestration through the real `playtime-task`
//! binary and scripted loopback Responses models:
//! - read-only checkout + private writable per-helper scratch dir
//! - claim-first helper reports + plain-code verification + bounded repair turn
//! - zero-token `wait_events` across parallel helpers on independent seats
//! - deterministic `diff_helper_claims` + `read_helper_report`
//! - verified helper ref accepted by `update_ledger`
//! - `cancel_helper` and confirmed process-tree cleanup with zero stale fences.
#[path = "../../playtime-strata/tests/support/mod.rs"]
mod strata;

use playtime_local::{PrivateDirectory, Token};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use strata::server::{Reply, Server};

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn references(body: &str) -> Vec<String> {
    let mut found: Vec<String> = vec![];
    for (at, _) in body.match_indices("tool-") {
        let rest = &body[at..];
        if let Some(name) = rest.find(".json").map(|end| &rest[..end + 5])
            && name
                .get(5..13)
                .is_some_and(|nonce| nonce.bytes().all(|b| b.is_ascii_hexdigit()))
            && !found.iter().any(|seen| seen == name)
        {
            found.push(name.into());
        }
    }
    found
}

// The loopback server sends the whole reply at once. A per-character burst
// for a report can fill the 256-event frontend queue on a slow writer and
// cancel a helper before the lead can verify its claims. Keep streaming
// multiple deltas while testing orchestration independently of disk speed.
const CHARS_PER_DELTA: usize = 16;

fn tool_call_stream(step: usize, name: &str, arguments: &Value) -> Vec<u8> {
    let mut stream = strata::Stream::new();
    stream.named_with_delta_chars(
        "function_call",
        name,
        &arguments.to_string(),
        "completed",
        CHARS_PER_DELTA,
    );
    for item in stream
        .events
        .iter_mut()
        .map(|event| &mut event["item"])
        .chain(stream.output.iter_mut())
        .filter(|item| item.get("call_id").is_some())
    {
        item["call_id"] = json!(format!("call_{step}"));
    }
    stream.terminal("completed");
    stream.bytes()
}

fn answer_stream(text: &str) -> Vec<u8> {
    let mut stream = strata::Stream::new();
    stream.named_with_delta_chars("message", "", text, "completed", CHARS_PER_DELTA);
    stream.terminal("completed");
    stream.bytes()
}

fn scripted_server<F>(mut handler: F) -> Server
where
    F: FnMut(usize, &Value) -> Vec<u8> + Send + 'static,
{
    let server = Server::new([]);
    let mut step = 0usize;
    server.state.lock().unwrap().fallback = Some(Box::new(move |body: &Value| {
        let current = step;
        step += 1;
        Reply::Events(handler(current, body))
    }));
    server
}

fn succeeded(output: &Output) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "playtime-lead-helpers-{}",
            Token::generate().unwrap().expose()
        ));
        PrivateDirectory::open(&root, true).unwrap();
        fs::create_dir(root.join("checkout")).unwrap();
        fs::write(root.join("checkout/README.md"), "columns=58\n").unwrap();
        Self(root.canonicalize().unwrap())
    }

    fn checkout(&self) -> PathBuf {
        self.0.join("checkout")
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn describe_protocol_covers_helper_and_lead_without_changing_worker() {
    let helper_out = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "helper",
            "--tool-backend",
            "in-place",
            "--describe-protocol",
        ])
        .output()
        .unwrap();
    succeeded(&helper_out);
    let helper_desc: Value = serde_json::from_slice(&helper_out.stdout).unwrap();
    assert_eq!(helper_desc["protocol"], "playtime-helper");
    assert_eq!(helper_desc["capability"], "playtime-helper-v1");
    assert_eq!(helper_desc["report"], "helper-claims-v1");

    let lead_out = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "lead",
            "--tool-backend",
            "in-place",
            "--describe-protocol",
        ])
        .output()
        .unwrap();
    succeeded(&lead_out);
    let lead_desc: Value = serde_json::from_slice(&lead_out.stdout).unwrap();
    assert_eq!(lead_desc["protocol"], "playtime-lead");
    assert_eq!(lead_desc["capability"], "playtime-lead-v1");
    assert!(
        lead_desc["lead_tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "diff_helper_claims")
    );
}

#[test]
fn lead_runs_parallel_helpers_verifies_claims_repairs_diffs_and_updates_ledger() {
    let fixture = Fixture::new();
    let nash_payload = br#"{"columns":58,"hit_rate":99.5}"#;
    let nash_sha = sha256_hex(nash_payload);
    let carson_payload = br#"{"columns":6554,"hit_rate":99.5}"#;
    let carson_sha = sha256_hex(carson_payload);

    // Helper seat 1 ("nash"): writes canonical.json in scratch, reads checkout README,
    // runs an exec check, and returns a clean claim-first report on attempt 1.
    let nash_sha_clone = nash_sha.clone();
    let nash_server = scripted_server(move |step, body| match step {
        0 => tool_call_stream(
            step,
            "write_file",
            &json!({"path": "canonical.json", "content": String::from_utf8_lossy(nash_payload)}),
        ),
        1 => tool_call_stream(step, "read_file", &json!({"path": "README.md"})),
        2 => tool_call_stream(step, "exec", &json!({"command": "echo nash-ok"})),
        3 => {
            let refs = references(&body.to_string());
            assert!(refs.len() >= 2, "expected captured refs, got {refs:?}");
            answer_stream(
                &json!({
                    "status": "done",
                    "claims": [
                        {
                            "id": "cols",
                            "statement": "Baseline columns compared equals 58",
                            "status": "verified",
                            "value": 58,
                            "unit": "columns",
                            "denominator": "58 baseline columns",
                            "evidence_refs": [refs[1], refs[2]]
                        },
                        {
                            "id": "hit_rate",
                            "statement": "Cache hit rate is 99.5%",
                            "status": "verified",
                            "value": 99.5,
                            "unit": "percent",
                            "denominator": "200 probes",
                            "evidence_refs": [refs[2]]
                        }
                    ],
                    "summary": "Verified 58 columns and 99.5% hit rate.",
                    "artifacts": [{
                        "path": "canonical.json",
                        "sha256": nash_sha_clone,
                        "description": "canonical nash JSON"
                    }],
                    "not_checked": ["native replay"],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        other => panic!("unexpected nash step {other}"),
    });

    // Helper seat 2 ("carson"): writes canonical.json (disagreeing on cols=6554),
    // first submits a bad report (malformed 92-char sha256 + missing denominator),
    // gets rejected by plain code, and fixes it on repair turn 1!
    let carson_sha_clone = carson_sha.clone();
    let carson_server = scripted_server(move |step, body| match step {
        0 => tool_call_stream(
            step,
            "write_file",
            &json!({"path": "canonical.json", "content": String::from_utf8_lossy(carson_payload)}),
        ),
        1 => tool_call_stream(step, "exec", &json!({"command": "echo carson-ok"})),
        2 => {
            let refs = references(&body.to_string());
            // Deliberately bad report: 92-char sha256 + missing denominator on percent.
            answer_stream(
                &json!({
                    "status": "done",
                    "claims": [
                        {
                            "id": "cols",
                            "statement": "Counted 6554 cells",
                            "status": "verified",
                            "value": 6554,
                            "unit": "cells",
                            "evidence_refs": [refs[1]]
                        },
                        {
                            "id": "hit_rate",
                            "statement": "Cache hit rate is 99.5%",
                            "status": "verified",
                            "value": 99.5,
                            "unit": "percent",
                            "evidence_refs": [refs[1]]
                        }
                    ],
                    "summary": "bad first draft",
                    "artifacts": [{
                        "path": "canonical.json",
                        "sha256": "a".repeat(92),
                        "description": "malformed hash"
                    }],
                    "not_checked": [],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        3 => {
            // Confirm repair feedback mentioned both plain-code failures.
            let text = body.to_string();
            assert!(
                text.contains("denominator") && text.contains("64 lowercase hex"),
                "expected plain-code repair diagnostics in {text}"
            );
            let refs = references(&text);
            answer_stream(
                &json!({
                    "status": "done",
                    "claims": [
                        {
                            "id": "cols",
                            "statement": "Counted 6554 cells",
                            "status": "verified",
                            "value": 6554,
                            "unit": "cells",
                            "denominator": "6554 cells",
                            "evidence_refs": [refs[1]]
                        },
                        {
                            "id": "hit_rate",
                            "statement": "Cache hit rate is 99.5%",
                            "status": "verified",
                            "value": 99.5,
                            "unit": "percent",
                            "denominator": "200 probes",
                            "evidence_refs": [refs[1]]
                        }
                    ],
                    "summary": "Repaired report with exact hash and denominator.",
                    "artifacts": [{
                        "path": "canonical.json",
                        "sha256": carson_sha_clone,
                        "description": "canonical carson JSON"
                    }],
                    "not_checked": [],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        other => panic!("unexpected carson step {other}"),
    });

    // Lead server: assigns both helpers, sleeps at zero tokens in wait_events(wait_all=true),
    // runs deterministic diff_helper_claims, reads helper report claims/artifacts/evidence_log,
    // closes pinned ledger item I1 citing ref:helper-001, runs an exec check, and finishes!
    let lead_server = scripted_server(move |step, body| match step {
        0 => tool_call_stream(
            step,
            "assign_helper",
            &json!({
                "seat": "nash",
                "label": "T01-nash",
                "brief": "Measure baseline columns and hit rate.",
                "expected_claim_ids": ["cols", "hit_rate"]
            }),
        ),
        1 => tool_call_stream(
            step,
            "assign_helper",
            &json!({
                "seat": "carson",
                "label": "T02-carson",
                "brief": "Measure baseline columns and hit rate independently.",
                "expected_claim_ids": ["cols", "hit_rate"]
            }),
        ),
        2 => tool_call_stream(
            step,
            "wait_events",
            &json!({"wait_all": true, "timeout_seconds": 120}),
        ),
        3 => tool_call_stream(
            step,
            "diff_helper_claims",
            &json!({"left_helper_id": "helper-001", "right_helper_id": "helper-002"}),
        ),
        4 => tool_call_stream(
            step,
            "read_helper_report",
            &json!({"helper_id": "helper-001", "section": "claims"}),
        ),
        5 => {
            // Extract evidence_ref from helper-001's verified claims to test section="evidence_log".
            let text = body.to_string();
            let ev_ref = references(&text)
                .into_iter()
                .next()
                .expect("helper evidence_ref in claims output");
            tool_call_stream(
                step,
                "read_helper_report",
                &json!({"helper_id": "helper-001", "section": "evidence_log", "evidence_ref": ev_ref}),
            )
        }
        6 => tool_call_stream(
            step,
            "update_ledger",
            &json!({
                "id": "I1",
                "status": "done",
                "evidence": ["ref:helper-001"]
            }),
        ),
        7 => tool_call_stream(step, "exec", &json!({"command": "cat README.md"})),
        8 => {
            // Grab the Lead's own exec evidence_ref (the last tool-*.json ref).
            let refs = references(&body.to_string());
            let lead_ref = refs.last().expect("lead exec ref").clone();
            answer_stream(
                &json!({
                    "status": "completed",
                    "summary": "Reconciled nash (58 columns) vs carson (6554 cells) via diff_helper_claims and closed I1.",
                    "changes": [],
                    "verification": [{"evidence_ref": lead_ref}],
                    "remaining_work": [],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        other => panic!("unexpected lead step {other}"),
    });

    // Write run inputs, model lock, pinned mission/rules/ledger, and helper-seats.json.
    let run_dir = fixture.0.join("lead-run");
    let records = PrivateDirectory::open(&run_dir, true).unwrap();
    let lock_bytes = serde_json::to_vec(&strata::lock()).unwrap();
    records.write_new("model.lock.json", &lock_bytes).unwrap();
    records
        .write_new(
            "prompt.txt",
            b"Run blind replication on nash and carson, diff claims, close I1.",
        )
        .unwrap();
    records
        .write_new("mission.md", b"Verify baseline column count.")
        .unwrap();
    records
        .write_new("rules.md", b"Helpers never modify checkout.")
        .unwrap();
    let initial_ledger = json!({
        "schema_version": 1,
        "items": [{
            "id": "I1",
            "title": "Verify baseline column count via helpers",
            "status": "open"
        }]
    });
    records
        .write_new(
            "initial-ledger.json",
            &serde_json::to_vec(&initial_ledger).unwrap(),
        )
        .unwrap();

    let model_lock_abs = run_dir.join("model.lock.json");
    let seats_json = json!({
        "schema_version": 1,
        "max_helpers": 8,
        "max_concurrent": 2,
        "seats": {
            "nash": {
                "endpoint": nash_server.endpoint,
                "model_lock": model_lock_abs,
                "wall_seconds": 180,
                "repair_turns": 1,
                "description": "Mock Nash"
            },
            "carson": {
                "endpoint": carson_server.endpoint,
                "model_lock": model_lock_abs,
                "wall_seconds": 60,
                "repair_turns": 1,
                "description": "Mock Carson"
            }
        }
    });
    let seats_dir = fixture.0.join("seats-cfg");
    let seats_priv = PrivateDirectory::open(&seats_dir, true).unwrap();
    seats_priv
        .write_new(
            "helper-seats.json",
            &serde_json::to_vec_pretty(&seats_json).unwrap(),
        )
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "lead",
            "--tool-backend",
            "in-place",
            "--environment-identity",
            "lead-e2e-test",
            "--endpoint",
            &lead_server.endpoint,
            "--model-lock",
            model_lock_abs.to_str().unwrap(),
            "--workspace",
            fixture.checkout().to_str().unwrap(),
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--state-dir",
            fixture.state().to_str().unwrap(),
            "--request",
            run_dir.join("prompt.txt").to_str().unwrap(),
            "--mission",
            run_dir.join("mission.md").to_str().unwrap(),
            "--rules",
            run_dir.join("rules.md").to_str().unwrap(),
            "--ledger",
            run_dir.join("initial-ledger.json").to_str().unwrap(),
            "--helper-seats",
            seats_dir.join("helper-seats.json").to_str().unwrap(),
            "--wall-seconds",
            "300",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    succeeded(&output);

    // 1. Lead server saw exactly 9 requests (0 wasted polling calls during wait_events).
    let lead_posts = lead_server.posts();
    assert_eq!(lead_posts.len(), 9, "expected exact 9 lead model requests");

    // 2. Inspect tool outputs received by the Lead across the run.
    let tool_outputs: Vec<Value> = lead_posts.last().unwrap()["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| serde_json::from_str(item["output"].as_str().unwrap()).unwrap())
        .collect();

    // wait_events output (index 2): both helpers finished and verified!
    let wait_out = &tool_outputs[2];
    assert_eq!(wait_out["timed_out"], false);
    assert_eq!(wait_out["events"].as_array().unwrap().len(), 2);
    assert!(
        wait_out["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|ev| ev["verified"] == true && ev["cleanup_complete"] == true)
    );

    // diff_helper_claims output (index 3): caught the cols mismatch (58 vs 6554) + artifact diff!
    let diff_out = &tool_outputs[3];
    assert_eq!(diff_out["total_claim_discrepancies"], 1);
    assert_eq!(diff_out["matched_claim_ids"], json!(["hit_rate"]));
    assert_eq!(diff_out["differences"][0]["id"], "cols");
    assert_eq!(
        diff_out["artifact_differences"].as_array().unwrap().len(),
        1
    );

    // evidence_log output (index 5): bounded log slice returned cleanly.
    assert!(
        tool_outputs[5]["content"]
            .as_str()
            .unwrap()
            .contains("schema_version")
    );

    // update_ledger output (index 6): ref:helper-001 accepted!
    assert_eq!(tool_outputs[6]["ok"], true);

    // 3. Verify durable receipts on disk.
    let worker_result = read_json(&run_dir.join("worker-result.json"));
    assert_eq!(worker_result["type"], "worker_finished");
    assert_eq!(worker_result["role"], "lead");
    assert_eq!(worker_result["status"], "completed");
    assert!(
        worker_result["helpers_summary_sha256"]
            .as_str()
            .unwrap()
            .len()
            == 64
    );

    let helpers_summary = read_json(&run_dir.join("helpers-summary.json"));
    assert_eq!(helpers_summary["dispatched"], 2);
    assert_eq!(helpers_summary["still_running"], 0);
    assert_eq!(helpers_summary["helpers"].as_array().unwrap().len(), 2);

    // Carson's receipt records exactly 1 repair turn used, and top-level usage
    // aggregates initial + repair turns to match merged timing.
    let carson_result = read_json(&run_dir.join("helpers/helper-002/run/helper-result.json"));
    assert_eq!(carson_result["type"], "helper_finished");
    assert_eq!(carson_result["repair_turns_used"], 1);
    let rejected_tokens = carson_result["rejected"][0]["usage"]["known_generated_tokens"]
        .as_u64()
        .unwrap();
    let total_tokens = carson_result["usage"]["known_generated_tokens"]
        .as_u64()
        .unwrap();
    assert!(
        total_tokens > rejected_tokens,
        "merged usage ({total_tokens}) must exceed rejected turn usage ({rejected_tokens})"
    );
    assert_eq!(
        helpers_summary["helpers"][1]["usage"]["known_generated_tokens"],
        carson_result["usage"]["known_generated_tokens"]
    );
    // Nash's dispatch received the full 180s seat wall budget (not clamped to 90s command cap).
    let nash_dispatch = read_json(&run_dir.join("helpers/helper-001/dispatch.json"));
    assert_eq!(nash_dispatch["wall_seconds"], 180);

    // Ledger saved with I1 done.
    let final_ledger = read_json(&run_dir.join("ledger.json"));
    assert_eq!(final_ledger["items"][0]["status"], "done");

    // Checkout untouched by helpers.
    assert_eq!(
        fs::read_to_string(fixture.checkout().join("README.md")).unwrap(),
        "columns=58\n"
    );
}

#[test]
fn cancel_helper_stops_running_helper_and_leaves_clean_fences() {
    let fixture = Fixture::new();

    // Helper starts a long sleep command; Lead cancels it and finishes.
    let slow_server = scripted_server(move |step, _body| match step {
        0 => tool_call_stream(step, "exec", &json!({"command": "sleep 60"})),
        _ => answer_stream(
            r#"{"status":"blocked","claims":[],"summary":"stopped","artifacts":[],"not_checked":[],"questions":[],"blockers":["cancelled"]}"#,
        ),
    });

    let lead_server = scripted_server(move |step, body| match step {
        0 => tool_call_stream(
            step,
            "assign_helper",
            &json!({"seat": "slow", "label": "slow-task", "brief": "Run long check."}),
        ),
        1 => {
            // Brief sleep via exec? No — call wait_events with short timeout (1s) to let helper start, then cancel!
            tool_call_stream(step, "wait_events", &json!({"timeout_seconds": 1}))
        }
        2 => tool_call_stream(
            step,
            "cancel_helper",
            &json!({"helper_id": "helper-001", "reason": "no longer needed"}),
        ),
        3 => tool_call_stream(step, "exec", &json!({"command": "echo done"})),
        4 => {
            let lead_ref = references(&body.to_string()).into_iter().last().unwrap();
            answer_stream(
                &json!({
                    "status": "completed",
                    "summary": "Cancelled slow helper cleanly.",
                    "changes": [],
                    "verification": [{"evidence_ref": lead_ref}],
                    "remaining_work": [],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        other => panic!("unexpected lead step {other}"),
    });

    let run_dir = fixture.0.join("cancel-run");
    let records = PrivateDirectory::open(&run_dir, true).unwrap();
    let lock_bytes = serde_json::to_vec(&strata::lock()).unwrap();
    records.write_new("model.lock.json", &lock_bytes).unwrap();
    records
        .write_new("prompt.txt", b"Start slow helper then cancel it.")
        .unwrap();
    let model_lock_abs = run_dir.join("model.lock.json");

    let seats_dir = fixture.0.join("seats-cancel");
    let seats_priv = PrivateDirectory::open(&seats_dir, true).unwrap();
    seats_priv
        .write_new(
            "helper-seats.json",
            &serde_json::to_vec_pretty(&json!({
                "schema_version": 1,
                "seats": {
                    "slow": {
                        "endpoint": slow_server.endpoint,
                        "model_lock": model_lock_abs,
                        "wall_seconds": 60,
                        "repair_turns": 0
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "lead",
            "--tool-backend",
            "in-place",
            "--environment-identity",
            "lead-cancel-test",
            "--endpoint",
            &lead_server.endpoint,
            "--model-lock",
            model_lock_abs.to_str().unwrap(),
            "--workspace",
            fixture.checkout().to_str().unwrap(),
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--state-dir",
            fixture.state().to_str().unwrap(),
            "--request",
            run_dir.join("prompt.txt").to_str().unwrap(),
            "--helper-seats",
            seats_dir.join("helper-seats.json").to_str().unwrap(),
            "--wall-seconds",
            "60",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    succeeded(&output);

    let outcome = read_json(&run_dir.join("helpers/helper-001/outcome.json"));
    assert_eq!(outcome["state"], "cancelled");
    assert_eq!(outcome["cleanup_complete"], true);

    let worker_result = read_json(&run_dir.join("worker-result.json"));
    assert_eq!(worker_result["cleanup"], json!({"status": "complete"}));
}

#[test]
fn lead_plain_text_while_helpers_active_nudges_wait_events_without_cancelling() {
    let fixture = Fixture::new();
    let helper_server = scripted_server(|step, body| match step {
        0 => tool_call_stream(step, "read_file", &json!({"path": "README.md"})),
        1 => {
            let ev_ref = references(&body.to_string())
                .into_iter()
                .next()
                .expect("read_file evidence_ref");
            answer_stream(
                &json!({
                    "status": "done",
                    "summary": "Read README cleanly.",
                    "claims": [{
                        "id": "readme_checked",
                        "statement": "README.md was read cleanly",
                        "status": "verified",
                        "value": "ok",
                        "evidence_refs": [ev_ref]
                    }],
                    "artifacts": [],
                    "not_checked": [],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        other => panic!("unexpected helper step {other}"),
    });

    // Lead dispatches helper-001, then accidentally emits plain text ("Sleeping at zero tokens...")
    // instead of calling wait_events. Controller must nudge it to call wait_events without
    // ending the turn or cancelling helper-001!
    let lead_server = scripted_server(|step, body| match step {
        0 => tool_call_stream(
            step,
            "assign_helper",
            &json!({
                "seat": "worker",
                "label": "audit-readme",
                "brief": "Read README.md and confirm.",
                "expected_claim_ids": ["readme_checked"]
            }),
        ),
        1 => answer_stream("Helper is running. Sleeping at zero tokens until it finishes."),
        2 => {
            let text = body.to_string();
            assert!(
                text.contains("active helper(s) are still running") && text.contains("helper-001"),
                "expected active-helper harness nudge in request body: {text}"
            );
            tool_call_stream(
                step,
                "wait_events",
                &json!({"wait_all": true, "timeout_seconds": 60}),
            )
        }
        3 => tool_call_stream(step, "exec", &json!({"command": "cat README.md"})),
        4 => {
            let lead_ref = references(&body.to_string())
                .into_iter()
                .last()
                .expect("lead exec ref");
            answer_stream(
                &json!({
                    "status": "completed",
                    "summary": "Recovered from plain-text wait via harness nudge and verified helper-001.",
                    "changes": [],
                    "verification": [{"evidence_ref": lead_ref}],
                    "remaining_work": [],
                    "questions": [],
                    "blockers": []
                })
                .to_string(),
            )
        }
        other => panic!("unexpected lead step {other}"),
    });

    let run_dir = fixture.0.join("nudge-run");
    let records = PrivateDirectory::open(&run_dir, true).unwrap();
    let lock_bytes = serde_json::to_vec(&strata::lock()).unwrap();
    records.write_new("model.lock.json", &lock_bytes).unwrap();
    records
        .write_new("prompt.txt", b"Assign helper and wait for its result.")
        .unwrap();
    let model_lock_abs = run_dir.join("model.lock.json");

    let seats_dir = fixture.0.join("seats-nudge");
    let seats_priv = PrivateDirectory::open(&seats_dir, true).unwrap();
    seats_priv
        .write_new(
            "helper-seats.json",
            &serde_json::to_vec_pretty(&json!({
                "schema_version": 1,
                "seats": {
                    "worker": {
                        "endpoint": helper_server.endpoint,
                        "model_lock": model_lock_abs,
                        "wall_seconds": 60,
                        "repair_turns": 0
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "lead",
            "--tool-backend",
            "in-place",
            "--environment-identity",
            "lead-nudge-test",
            "--endpoint",
            &lead_server.endpoint,
            "--model-lock",
            model_lock_abs.to_str().unwrap(),
            "--workspace",
            fixture.checkout().to_str().unwrap(),
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--state-dir",
            fixture.state().to_str().unwrap(),
            "--request",
            run_dir.join("prompt.txt").to_str().unwrap(),
            "--helper-seats",
            seats_dir.join("helper-seats.json").to_str().unwrap(),
            "--wall-seconds",
            "60",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    succeeded(&output);

    let outcome = read_json(&run_dir.join("helpers/helper-001/outcome.json"));
    assert_eq!(outcome["state"], "completed");
    assert_eq!(outcome["verified"], true);
    assert_eq!(outcome["cleanup_complete"], true);

    let summary = read_json(&run_dir.join("helpers-summary.json"));
    assert_eq!(summary["still_running"], 0);
    assert_eq!(summary["helpers"][0]["verified"], true);
}

#[test]
fn shared_endpoint_helpers_defer_until_wait_events_and_run_strictly_serially() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let fixture = Fixture::new();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let in_flight_ref = Arc::clone(&in_flight);
    let max_conc_ref = Arc::clone(&max_concurrent);

    // One shared server simulating Mario's --parallel 1 Strata endpoint:
    // asserts zero overlapping requests across Lead + helper-001 + helper-002.
    let lead_step = Arc::new(AtomicUsize::new(0));
    let helper1_step = Arc::new(AtomicUsize::new(0));
    let helper2_step = Arc::new(AtomicUsize::new(0));
    let shared_server = scripted_server(move |_global_step, body| {
        let active = in_flight_ref.fetch_add(1, Ordering::SeqCst) + 1;
        max_conc_ref.fetch_max(active, Ordering::SeqCst);
        assert_eq!(
            active, 1,
            "overlapping request detected on shared single-slot endpoint!"
        );
        // Hold briefly to catch any concurrent caller racing the server.
        std::thread::sleep(std::time::Duration::from_millis(25));
        let text = body.to_string();
        let reply = if text.contains("brief-seat-a") && !text.contains("assign_helper") {
            let s = helper1_step.fetch_add(1, Ordering::SeqCst);
            match s {
                0 => tool_call_stream(s, "read_file", &json!({"path": "README.md"})),
                1 => {
                    let ev_ref = references(&text).into_iter().next().expect("h1 ref");
                    answer_stream(
                        &json!({
                            "status": "done",
                            "summary": "Seat A checked columns.",
                            "claims": [{
                                "id": "columns_count",
                                "statement": "README records 58 columns",
                                "status": "verified",
                                "value": 58,
                                "unit": "columns",
                                "evidence_refs": [ev_ref]
                            }],
                            "artifacts": [],
                            "not_checked": [],
                            "questions": [],
                            "blockers": []
                        })
                        .to_string(),
                    )
                }
                other => panic!("unexpected helper-001 step {other}"),
            }
        } else if text.contains("brief-seat-b") && !text.contains("assign_helper") {
            let s = helper2_step.fetch_add(1, Ordering::SeqCst);
            match s {
                0 => tool_call_stream(s, "read_file", &json!({"path": "README.md"})),
                1 => {
                    let ev_ref = references(&text).into_iter().next().expect("h2 ref");
                    answer_stream(
                        &json!({
                            "status": "done",
                            "summary": "Seat B checked columns independently.",
                            "claims": [{
                                "id": "columns_count",
                                "statement": "README records 58 columns",
                                "status": "verified",
                                "value": 58,
                                "unit": "columns",
                                "evidence_refs": [ev_ref]
                            }],
                            "artifacts": [],
                            "not_checked": [],
                            "questions": [],
                            "blockers": []
                        })
                        .to_string(),
                    )
                }
                other => panic!("unexpected helper-002 step {other}"),
            }
        } else {
            let s = lead_step.fetch_add(1, Ordering::SeqCst);
            match s {
                0 => tool_call_stream(
                    s,
                    "assign_helper",
                    &json!({
                        "seat": "nash",
                        "label": "seat-a",
                        "brief": "brief-seat-a: read README.md and report columns_count.",
                        "expected_claim_ids": ["columns_count"]
                    }),
                ),
                1 => {
                    assert!(
                        text.contains("queued") && text.contains("shared_endpoint"),
                        "expected shared-endpoint helper to queue until wait_events: {text}"
                    );
                    tool_call_stream(
                        s,
                        "assign_helper",
                        &json!({
                            "seat": "carson",
                            "label": "seat-b",
                            "brief": "brief-seat-b: read README.md and report columns_count.",
                            "expected_claim_ids": ["columns_count"]
                        }),
                    )
                }
                2 => tool_call_stream(
                    s,
                    "wait_events",
                    &json!({"wait_all": true, "timeout_seconds": 60}),
                ),
                3 => tool_call_stream(
                    s,
                    "diff_helper_claims",
                    &json!({"left_helper_id": "helper-001", "right_helper_id": "helper-002"}),
                ),
                4 => tool_call_stream(s, "exec", &json!({"command": "cat README.md"})),
                5 => {
                    let lead_ref = references(&text).into_iter().last().expect("lead ref");
                    answer_stream(
                        &json!({
                            "status": "completed",
                            "summary": "Both shared-endpoint helpers ran serially inside wait_events and agreed on columns=58.",
                            "changes": [],
                            "verification": [{"evidence_ref": lead_ref}],
                            "remaining_work": [],
                            "questions": [],
                            "blockers": []
                        })
                        .to_string(),
                    )
                }
                other => panic!("unexpected lead step {other}"),
            }
        };
        in_flight_ref.fetch_sub(1, Ordering::SeqCst);
        reply
    });

    let run_dir = fixture.0.join("shared-ep-run");
    let records = PrivateDirectory::open(&run_dir, true).unwrap();
    let lock_bytes = serde_json::to_vec(&strata::lock()).unwrap();
    records.write_new("model.lock.json", &lock_bytes).unwrap();
    records
        .write_new("prompt.txt", b"Run both shared-endpoint seats cleanly.")
        .unwrap();
    let model_lock_abs = run_dir.join("model.lock.json");

    let seats_dir = fixture.0.join("seats-shared");
    let seats_priv = PrivateDirectory::open(&seats_dir, true).unwrap();
    seats_priv
        .write_new(
            "helper-seats.json",
            &serde_json::to_vec_pretty(&json!({
                "schema_version": 1,
                "max_concurrent": 2,
                "seats": {
                    "nash": {
                        "endpoint": shared_server.endpoint,
                        "model_lock": model_lock_abs,
                        "wall_seconds": 60,
                        "repair_turns": 0
                    },
                    "carson": {
                        "endpoint": shared_server.endpoint,
                        "model_lock": model_lock_abs,
                        "wall_seconds": 60,
                        "repair_turns": 0
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "lead",
            "--tool-backend",
            "in-place",
            "--environment-identity",
            "lead-shared-ep-test",
            "--endpoint",
            &shared_server.endpoint,
            "--model-lock",
            model_lock_abs.to_str().unwrap(),
            "--workspace",
            fixture.checkout().to_str().unwrap(),
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--state-dir",
            fixture.state().to_str().unwrap(),
            "--request",
            run_dir.join("prompt.txt").to_str().unwrap(),
            "--helper-seats",
            seats_dir.join("helper-seats.json").to_str().unwrap(),
            "--wall-seconds",
            "60",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    succeeded(&output);

    assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
    for hid in ["helper-001", "helper-002"] {
        let outcome = read_json(&run_dir.join(format!("helpers/{hid}/outcome.json")));
        assert_eq!(outcome["state"], "completed");
        assert_eq!(outcome["verified"], true);
        assert_eq!(outcome["cleanup_complete"], true);
        assert_eq!(outcome["shared_endpoint"], true);
        assert!(outcome["queued_ms"].as_u64().is_some());
        let ht = &outcome["timing"];
        assert!(ht["model_calls"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(
            ht["model_work_ms"].as_u64().unwrap()
                + ht["model_compaction_ms"].as_u64().unwrap()
                + ht["model_handoff_ms"].as_u64().unwrap()
                + ht["tool_ms"].as_u64().unwrap()
                + ht["wait_events_ms"].as_u64().unwrap()
                + ht["cleanup_ms"].as_u64().unwrap()
                + ht["harness_ms"].as_u64().unwrap(),
            ht["wall_ms"].as_u64().unwrap()
        );
    }
    let summary = read_json(&run_dir.join("helpers-summary.json"));
    assert_eq!(summary["still_running"], 0);
    assert_eq!(summary["dispatched"], 2);
    let helpers = summary["helpers"].as_array().unwrap();
    assert_eq!(helpers.len(), 2);
    assert!(helpers[1]["queued_ms"].as_u64().unwrap_or(0) > 0);
    assert!(helpers[0]["timing"]["wall_ms"].as_u64().is_some());
    let lead_result = read_json(&run_dir.join("worker-result.json"));
    let lt = &lead_result["timing"];
    assert!(lt["wait_events_calls"].as_u64().unwrap_or(0) >= 1);
    assert!(lt["wait_events_ms"].as_u64().unwrap_or(0) > 0);
    assert_eq!(
        lt["model_work_ms"].as_u64().unwrap()
            + lt["model_compaction_ms"].as_u64().unwrap()
            + lt["model_handoff_ms"].as_u64().unwrap()
            + lt["tool_ms"].as_u64().unwrap()
            + lt["wait_events_ms"].as_u64().unwrap()
            + lt["cleanup_ms"].as_u64().unwrap()
            + lt["harness_ms"].as_u64().unwrap(),
        lt["wall_ms"].as_u64().unwrap()
    );
}
