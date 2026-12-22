//! In-place project tools through the real task binary and a scripted loopback
//! model: commands, evidence, process cleanup and the session binding. No live
//! inference and no containers.
#[path = "../../playtime-strata/tests/support/mod.rs"]
mod strata;

use playtime_chat::readonly::digest;
use playtime_local::{PrivateDirectory, Token};
use serde_json::{Value, json};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use strata::server::{Reply, Server};

const REQUEST: &[u8] = b"Run the check and report it.";
const CHECK: &str = "printf checked > result.txt && cat result.txt";
/// Leaves a background process in the command's group and two that escape it
/// in sessions of their own, one orphaned at once. Their output is closed, so
/// exec returns after it has seen their PIDs.
const SPAWN: &str = "sleep 300 > /dev/null 2>&1 & echo $! > background.pid; \
    setsid sh -c 'echo $$ > escaped.pid; exec sleep 301' > /dev/null 2>&1 < /dev/null & \
    ( setsid sh -c 'echo $$ > orphan.pid; exec sleep 302' > /dev/null 2>&1 < /dev/null & ); \
    while [ ! -s escaped.pid ] || [ ! -s orphan.pid ]; do sleep 0.05; done";
const PIDS: [&str; 3] = ["background.pid", "escaped.pid", "orphan.pid"];
/// A command that leaves an escaped process, then waits until it is stopped.
const HANG: &str = "setsid sh -c 'echo $$ > escaped.pid; exec sleep 303' > /dev/null 2>&1 < /dev/null & \
    echo $$ > hang.pid; while [ ! -s escaped.pid ]; do sleep 0.05; done; exec sleep 600";
/// They are all still running at the next command, which then times out.
const ALIVE: &str = "for f in background.pid escaped.pid orphan.pid; do kill -0 \"$(cat $f)\" || exit 1; done; echo alive; exec sleep 30";

/// Every evidence reference in a request, in order, as the model would copy it.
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

enum Step {
    Exec(Value),
    Call(&'static str, Value),
    /// A final message, given the first evidence reference.
    Answer(fn(&str) -> String),
    AnswerLatest(fn(&str) -> String),
}

/// A loopback model that takes `steps` in order, one per request.
fn model(steps: Vec<Step>) -> Server {
    let server = Server::new([]);
    let mut steps = steps.into_iter().enumerate();
    server.state.lock().unwrap().fallback = Some(Box::new(move |body: &Value| {
        let mut stream = strata::Stream::new();
        match steps.next().expect("an unscripted model request") {
            (step, Step::Exec(arguments)) => {
                stream.named("function_call", "exec", &arguments.to_string(), "completed");
                // Each call in the conversation needs its own ID.
                for item in stream
                    .events
                    .iter_mut()
                    .map(|event| &mut event["item"])
                    .chain(stream.output.iter_mut())
                    .filter(|item| item.get("call_id").is_some())
                {
                    item["call_id"] = json!(format!("call_{step}"));
                }
            }
            (step, Step::Call(name, arguments)) => {
                stream.named("function_call", name, &arguments.to_string(), "completed");
                for item in stream
                    .events
                    .iter_mut()
                    .map(|event| &mut event["item"])
                    .chain(stream.output.iter_mut())
                    .filter(|item| item.get("call_id").is_some())
                {
                    item["call_id"] = json!(format!("call_{step}"));
                }
            }
            (_, Step::Answer(answer)) => {
                let first = references(&body.to_string()).into_iter().next();
                stream.item("message", &answer(&first.unwrap_or_default()), "completed");
            }
            (_, Step::AnswerLatest(answer)) => {
                let latest = references(&body.to_string()).into_iter().last();
                stream.item("message", &answer(&latest.unwrap_or_default()), "completed");
            }
        }
        stream.terminal("completed");
        Reply::Events(stream.bytes())
    }));
    server
}

fn report(reference: &str) -> String {
    json!({"status":"completed","summary":"Checked","changes":[],
        "verification":[{"evidence_ref":reference}],"remaining_work":[],"questions":[],"blockers":[]})
    .to_string()
}

/// A private root holding a checkout, the task's state and its run directories.
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "playtime-inplace-task-{}",
            Token::generate().unwrap().expose()
        ));
        PrivateDirectory::open(&root, true).unwrap();
        std::fs::create_dir(root.join("checkout")).unwrap();
        Self(root.canonicalize().unwrap())
    }
    fn checkout(&self) -> PathBuf {
        self.0.join("checkout")
    }
    /// A new run directory with the request, the model lock and `inputs`.
    fn run(&self, inputs: &[(&str, &[u8])]) -> PathBuf {
        let run = self
            .0
            .join(format!("run-{}", Token::generate().unwrap().expose()));
        let records = PrivateDirectory::open(&run, true).unwrap();
        records.write_new("prompt.txt", REQUEST).unwrap();
        records
            .write_new(
                "model.lock.json",
                &serde_json::to_vec(&strata::lock()).unwrap(),
            )
            .unwrap();
        for (name, bytes) in inputs {
            records.write_new(name, bytes).unwrap();
        }
        run
    }
    /// The task binary's command line for one in-place run.
    fn task(&self, run: &Path, endpoint: &str, arguments: &[&str]) -> Command {
        self.backend(run, endpoint, "in-place", arguments)
    }
    fn backend(&self, run: &Path, endpoint: &str, backend: &str, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_playtime-task"));
        command
            .current_dir(run)
            .args(["--tool-backend", backend, "--endpoint", endpoint])
            .args(["--model-lock", "model.lock.json"])
            .arg("--state-dir")
            .arg(self.0.join("state"))
            .arg("--workspace")
            .arg(self.checkout())
            .arg("--run-dir")
            .arg(run)
            .args(["--request", "prompt.txt", "--wall-seconds", "120"])
            .args(arguments)
            .stdin(Stdio::null());
        command
    }
    /// The project's private state, where the active fence would be.
    fn project(&self) -> PathBuf {
        let metadata = std::fs::metadata(self.checkout()).unwrap();
        self.0
            .join("state")
            .join(format!("project-{}-{}", metadata.dev(), metadata.ino()))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// A successful run, or its error and events.
fn succeeded(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

/// The tool results the model was sent, from the newest request.
fn tool_results(server: &Server) -> Vec<Value> {
    let posts = server.posts();
    posts.last().unwrap()["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| serde_json::from_str(item["output"].as_str().unwrap()).unwrap())
        .collect()
}

#[test]
fn in_place_is_described_and_only_selected_explicitly() {
    let output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args(["--tool-backend", "in-place", "--describe-protocol"])
        .output()
        .unwrap();
    succeeded(&output);
    let description: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(description["tools"], "project-inplace-v1");
    assert_eq!(
        description["tool_backends"]["in-place"],
        "project-inplace-v1"
    );
    assert_eq!(
        description["contract_invocation"]["tool_backends"]["in-place"],
        "project-inplace-v1"
    );
    assert_eq!(
        description["readonly_invocation"]["tool_backends"]["in-place"],
        "project-inplace-v1"
    );
    let ro_output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .args([
            "--role",
            "reviewer",
            "--tool-backend",
            "in-place",
            "--describe-protocol",
        ])
        .output()
        .unwrap();
    succeeded(&ro_output);
    let ro_description: Value = serde_json::from_slice(&ro_output.stdout).unwrap();
    assert_eq!(ro_description["tools"], "project-inplace-v1");
    assert_eq!(
        ro_description["tool_backends"]["in-place"],
        "project-inplace-v1"
    );

    let fixture = Fixture::new();
    let server = model(vec![]);
    for arguments in [
        &[][..],
        &["--environment-identity", ""],
        &["--environment-identity", "bell\u{7}"],
        &[
            "--environment-identity",
            "env",
            "--image-lock",
            "image.json",
        ],
        &[
            "--environment-identity",
            "env",
            "--native-policy",
            "policy.json",
        ],
        &["--environment-identity", "env", "--role", "reviewer"],
        &[
            "--environment-identity",
            "env",
            "--allow-private-endpoint",
            "8.8.8.8",
        ],
        &[
            "--environment-identity",
            "env",
            "--allow-private-endpoint",
            "127.0.0.1",
        ],
    ] {
        let run = fixture.run(&[]);
        let output = fixture
            .task(&run, &server.endpoint, arguments)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{arguments:?}");
        // Refused before any record, lease or model contact.
        assert!(!run.join("worker-invoked.json").exists(), "{arguments:?}");
    }
    // Other backends take no environment identity or private endpoint.
    for arguments in [
        ["--environment-identity", "env"],
        ["--allow-private-endpoint", "10.0.0.1"],
    ] {
        let run = fixture.run(&[]);
        let output = fixture
            .backend(
                &run,
                &server.endpoint,
                "docker",
                &[&["--image-lock", "image.json"][..], &arguments].concat(),
            )
            .output()
            .unwrap();
        assert!(!output.status.success(), "{arguments:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("in-place"));
    }
    // The endpoint must be loopback or the one configured private address.
    for (endpoint, arguments, refusal) in [
        (
            "http://10.255.255.1:9/v1",
            &[][..],
            "requires a loopback HTTP endpoint,",
        ),
        (
            "http://10.255.255.2:9/v1",
            &["--allow-private-endpoint", "10.255.255.1"],
            "or the configured private address",
        ),
    ] {
        let run = fixture.run(&[]);
        let output = fixture
            .task(
                &run,
                endpoint,
                &[&["--environment-identity", "env"], arguments].concat(),
            )
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(refusal),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(server.paths().is_empty());
    assert!(!fixture.project().join("active").exists());
}

#[test]
fn a_worker_runs_in_place_and_its_turn_stops_every_process_it_left() {
    let fixture = Fixture::new();
    let server = model(vec![
        Step::Exec(json!({"command":CHECK})),
        Step::Exec(json!({"command":SPAWN})),
        Step::Exec(json!({"command":ALIVE,"timeout_seconds":1})),
        Step::Answer(report),
    ]);
    let run = fixture.run(&[]);
    // A private address may be allowed while the endpoint stays on loopback.
    let output = fixture
        .task(
            &run,
            &server.endpoint,
            &[
                "--environment-identity",
                "host:test",
                "--allow-private-endpoint",
                "10.255.255.1",
            ],
        )
        .output()
        .unwrap();
    succeeded(&output);
    let checkout = fixture.checkout();
    assert_eq!(
        std::fs::read(checkout.join("result.txt")).unwrap(),
        b"checked"
    );

    // Background and escaped processes ran until the turn ended.
    let results = tool_results(&server);
    assert_eq!(results[0]["stdout"], "checked");
    assert_eq!(results[0]["exit_code"], 0);
    assert_eq!(results[2]["stdout"], "alive\n");
    assert_eq!(results[2]["timed_out"], true);
    assert_eq!(results[2]["exit_code"], -9);
    // Then cleanup killed and reaped them, and removed the fence.
    for name in PIDS {
        let pid = std::fs::read_to_string(checkout.join(name)).unwrap();
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "{name} {pid} survived the turn"
        );
    }
    assert!(!fixture.project().join("active").exists());

    let result = read(&run.join("worker-result.json"));
    assert_eq!(result["type"], "worker_finished");
    assert_eq!(result["cleanup"]["status"], "complete");
    let report = read(&run.join("worker-report.json"));
    assert_eq!(
        report["verification"],
        json!([{"command":CHECK,"exit_code":0,"log_path":report["verification"][0]["log_path"]}])
    );
    let evidence = std::fs::read_dir(run.join("artifacts")).unwrap().count();
    assert_eq!(evidence, 3);
    let execution = read(&run.join("worker-invoked.json"))["execution"].clone();
    assert_eq!(execution["capability"], "project-inplace-v1");
    assert_eq!(execution["environment"], "host:test");
    assert_eq!(execution["workspace"], json!(checkout));
    let session = result["session_id"].as_str().unwrap();
    assert_eq!(
        read(
            &fixture
                .0
                .join("state")
                .join(session)
                .join("inplace-execution.json")
        ),
        execution
    );
    // The instructions name the actual checkout.
    let first = server.posts()[0].to_string();
    assert!(first.contains(&format!("actual checkout {}.", checkout.display())));

    // A saved session resumes only in the environment it was bound to.
    for (identity, accepted) in [("host:test", true), ("image@sha256:other", false)] {
        let run = fixture.run(&[]);
        let output = fixture
            .task(
                &run,
                &server.endpoint,
                &[
                    "--environment-identity",
                    identity,
                    "--worker-session",
                    session,
                    "--check-inputs",
                ],
            )
            .output()
            .unwrap();
        assert_eq!(output.status.success(), accepted, "{identity}");
    }
}

#[test]
fn a_contract_invocation_runs_in_place() {
    let contract = serde_json::to_vec(&json!({"type":"object","additionalProperties":false,
        "required":["status","verification"],
        "properties":{"status":{"type":"string","enum":["checkpoint","completed"]},
            "verification":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,
                "required":["command","exit_code","log_path"],
                "properties":{"command":{"type":"string"},"exit_code":{"type":"integer"},"log_path":{"type":"string"}}}}}}))
    .unwrap();
    let fixture = Fixture::new();
    let server = model(vec![
        Step::Exec(json!({"command":CHECK})),
        Step::Answer(|reference| {
            json!({"status":"completed","verification":[{"evidence_ref":reference}]}).to_string()
        }),
    ]);
    let run = fixture.run(&[("schema.json", &contract)]);
    let output = fixture
        .task(
            &run,
            &server.endpoint,
            &[
                "--environment-identity",
                "image@sha256:1",
                "--output-contract",
                "schema.json",
                "--output-contract-sha256",
                &digest(&contract),
                "--request-sha256",
                &digest(REQUEST),
                "--evidence-property",
                "verification",
            ],
        )
        .output()
        .unwrap();
    succeeded(&output);
    let result = read(&run.join("invocation-result.json"));
    assert_eq!(result["type"], "invocation_finished");
    assert_eq!(result["cleanup"]["status"], "complete");
    assert_eq!(
        result["invocation"]["execution"]["capability"],
        "project-inplace-v1"
    );
    assert_eq!(
        result["invocation"]["execution"]["environment"],
        "image@sha256:1"
    );
    let response = read(&run.join("response.json"));
    assert_eq!(response["verification"][0]["command"], CHECK);
    assert_eq!(response["verification"][0]["exit_code"], 0);
    let first = server.posts()[0].to_string();
    assert!(first.contains(&format!(
        "actual checkout {}.",
        fixture.checkout().display()
    )));
    assert!(!fixture.project().join("active").exists());
}

#[test]
fn a_cancelled_worker_stops_its_command_and_what_it_left() {
    let fixture = Fixture::new();
    let server = model(vec![Step::Exec(json!({"command":HANG}))]);
    let run = fixture.run(&[]);
    let mut task = fixture
        .task(&run, &server.endpoint, &["--environment-identity", "env"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let checkout = fixture.checkout();
    let started = std::time::Instant::now();
    while !["hang.pid", "escaped.pid"]
        .iter()
        .all(|name| std::fs::read(checkout.join(name)).is_ok_and(|pid| pid.ends_with(b"\n")))
    {
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(task.id() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert_eq!(task.wait().unwrap().code(), Some(130));
    for name in ["hang.pid", "escaped.pid"] {
        let pid = std::fs::read_to_string(checkout.join(name)).unwrap();
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "{name} {pid} survived cancellation"
        );
    }
    // Cleanup was confirmed, so no fence needs manual inspection.
    assert!(!fixture.project().join("active").exists());
}

#[test]
fn a_readonly_role_runs_in_place_denies_write_file_and_supports_repair() {
    let contract = serde_json::to_vec(&json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["decision", "notes"],
        "properties": {
            "decision": {"type": "string", "enum": ["approved", "changes_requested"]},
            "notes": {"type": "string", "minLength": 1}
        }
    }))
    .unwrap();
    let fixture = Fixture::new();
    std::fs::write(fixture.checkout().join("README.md"), "hello review\n").unwrap();
    let server = model(vec![
        Step::Call("read_file", json!({"path": "README.md"})),
        Step::Call(
            "write_file",
            json!({"path": "forbidden.txt", "content": "nope"}),
        ),
        Step::Answer(|_| "not json".into()),
        Step::Answer(|_| {
            json!({"decision": "approved", "notes": "verified read-only"}).to_string()
        }),
    ]);
    let run = fixture.run(&[("schema.json", &contract)]);
    let output = fixture
        .task(
            &run,
            &server.endpoint,
            &[
                "--role",
                "reviewer",
                "--environment-identity",
                "image@sha256:ro",
                "--output-contract",
                "schema.json",
                "--output-contract-sha256",
                &digest(&contract),
                "--request-sha256",
                &digest(REQUEST),
                "--repair-turns",
                "1",
            ],
        )
        .output()
        .unwrap();
    succeeded(&output);
    assert!(!fixture.checkout().join("forbidden.txt").exists());
    let results = tool_results(&server);
    assert!(
        results
            .iter()
            .any(|r| r["error"].as_str().is_some_and(|e| e.contains("denied"))),
        "expected write_file denial in tool results: {results:?}"
    );
    let result = read(&run.join("invocation-result.json"));
    assert_eq!(result["type"], "invocation_finished");
    assert_eq!(result["repair_turns_used"], 1);
    assert_eq!(result["invocation"]["role"], "reviewer");
    assert_eq!(
        result["invocation"]["execution"]["capability"],
        "project-inplace-v1"
    );
    assert_eq!(result["invocation"]["execution"]["read_only"], true);
    let response = read(&run.join("response.json"));
    assert_eq!(response["decision"], "approved");
    assert!(!fixture.project().join("active").exists());
}

#[test]
fn a_long_work_worker_runs_in_place_with_ledger_and_structured_summary() {
    let fixture = Fixture::new();
    let ledger = serde_json::to_vec(&json!({
        "schema_version": 1,
        "items": [{"id": "L1", "title": "Run check", "status": "open", "owner": "worker"}]
    }))
    .unwrap();
    let server = model(vec![
        Step::Exec(json!({"command": CHECK})),
        Step::Call(
            "update_ledger",
            json!({"id": "L1", "status": "done", "evidence": [format!("cmd:{CHECK}")]}),
        ),
        Step::Answer(report),
        // Resumed turn 2 with --summary-override
        Step::Exec(json!({"command": CHECK})),
        Step::AnswerLatest(report),
    ]);
    let run = fixture.run(&[
        ("mission.md", b"Run the check cleanly."),
        ("rules.md", b"R1: Obey scope."),
        ("initial-ledger.json", &ledger),
    ]);
    let output = fixture
        .task(
            &run,
            &server.endpoint,
            &[
                "--environment-identity",
                "image@sha256:b2",
                "--mission",
                "mission.md",
                "--rules",
                "rules.md",
                "--ledger",
                "initial-ledger.json",
                "--structured-summary",
            ],
        )
        .output()
        .unwrap();
    succeeded(&output);
    let saved_ledger = read(&run.join("ledger.json"));
    assert_eq!(saved_ledger["items"][0]["status"], "done");
    let summary = read(&run.join("long-work-summary.json"));
    assert_eq!(summary["in_force"]["done_ids"], json!(["L1"]));
    assert_eq!(summary["in_force"]["ledger_revision"], 1);
    assert!(!fixture.project().join("active").exists());

    // Resume the same worker session with a caller/supervisor --summary-override file.
    let session_id = read(&run.join("worker-result.json"))["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let override_body = b"## Rules in force\n- R1: Obey scope.\n## Open items\n- none\n## Items done\n- L1: done\n## Work in progress\n- none\n## Settled results\n- Supervisor override applied\n## Open questions\n- none\n## Free notes\n- smoke";
    let run2 = fixture.run(&[
        ("mission.md", b"Run the check cleanly."),
        ("rules.md", b"R1: Obey scope."),
        ("initial-ledger.json", &ledger),
        ("override.md", override_body),
    ]);
    let output2 = fixture
        .task(
            &run2,
            &server.endpoint,
            &[
                "--environment-identity",
                "image@sha256:b2",
                "--worker-session",
                &session_id,
                "--mission",
                "mission.md",
                "--rules",
                "rules.md",
                "--ledger",
                "initial-ledger.json",
                "--structured-summary",
                "--summary-override",
                "override.md",
            ],
        )
        .output()
        .unwrap();
    succeeded(&output2);
    let summary2 = read(&run2.join("long-work-summary.json"));
    assert_eq!(summary2["summary_overrides"].as_array().unwrap().len(), 1);
    assert_eq!(summary2["latest_summary"]["source"], "override");
    assert!(
        summary2["latest_summary"]["text"]
            .as_str()
            .unwrap()
            .contains("Supervisor override applied")
    );
    let sent = server.posts();
    assert!(
        serde_json::to_string(sent.last().unwrap())
            .unwrap()
            .contains("Supervisor override applied"),
        "resumed model must receive the overridden summary"
    );
}

#[test]
fn rejected_worker_and_contract_reports_still_save_long_work_artifacts() {
    let override_body = b"## Rules in force\n- R1: Obey scope.\n## Open items\n- none\n## Items done\n- none\n## Work in progress\n- none\n## Settled results\n- Override retained on rejection\n## Open questions\n- none\n## Free notes\n- smoke";

    // 1) Worker mode: worker::save_report rejects a completed report without passing checks.
    let fixture = Fixture::new();
    let server = model(vec![Step::Answer(|_| {
        json!({
            "status": "completed",
            "summary": "claimed done without checks",
            "changes": [],
            "verification": [],
            "remaining_work": [],
            "questions": [],
            "blockers": []
        })
        .to_string()
    })]);
    let run = fixture.run(&[("override.md", override_body)]);
    let output = fixture
        .task(
            &run,
            &server.endpoint,
            &[
                "--environment-identity",
                "image@sha256:reject-worker",
                "--structured-summary",
                "--summary-override",
                "override.md",
            ],
        )
        .output()
        .unwrap();
    assert!(!output.status.success(), "invalid worker report must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("completed requires passing checks and no unresolved work"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = read(&run.join("long-work-summary.json"));
    assert_eq!(summary["summary_overrides"].as_array().unwrap().len(), 1);
    assert_eq!(summary["latest_summary"]["source"], "override");
    assert!(
        summary["latest_summary"]["text"]
            .as_str()
            .unwrap()
            .contains("Override retained on rejection")
    );

    // 2) Contract mode: exhausted repair turns still retain long-work artifacts.
    let contract = serde_json::to_vec(&json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["ok"],
        "properties": {"ok": {"type": "boolean"}}
    }))
    .unwrap();
    let fixture2 = Fixture::new();
    let server2 = model(vec![Step::Answer(|_| "not json".into())]);
    let run2 = fixture2.run(&[("schema.json", &contract), ("override.md", override_body)]);
    let output2 = fixture2
        .task(
            &run2,
            &server2.endpoint,
            &[
                "--role",
                "worker",
                "--environment-identity",
                "image@sha256:reject-contract",
                "--output-contract",
                "schema.json",
                "--output-contract-sha256",
                &digest(&contract),
                "--request-sha256",
                &digest(REQUEST),
                "--repair-turns",
                "0",
                "--structured-summary",
                "--summary-override",
                "override.md",
            ],
        )
        .output()
        .unwrap();
    assert!(
        !output2.status.success(),
        "invalid contract output must fail"
    );
    let inv = read(&run2.join("invocation-result.json"));
    assert_eq!(inv["type"], "invocation_failed");
    let summary2 = read(&run2.join("long-work-summary.json"));
    assert_eq!(summary2["summary_overrides"].as_array().unwrap().len(), 1);
    assert_eq!(summary2["latest_summary"]["source"], "override");
}

#[test]
fn non_finished_worker_turn_still_saves_verified_ledger_and_observed_counts() {
    let fixture = Fixture::new();
    let ledger = serde_json::to_vec(&json!({
        "schema_version": 1,
        "items": [
            {"id": "L1", "title": "Write out.txt", "status": "open"},
            {"id": "L2", "title": "Follow-up check", "status": "open"}
        ]
    }))
    .unwrap();
    let server = model(vec![
        Step::Call(
            "write_file",
            json!({"path": "out.txt", "content": "done\n"}),
        ),
        Step::Call(
            "update_ledger",
            json!({
                "id": "L1",
                "status": "done",
                "evidence": ["file:out.txt"],
                "notes": "Closed before hitting wall limit."
            }),
        ),
        Step::Exec(json!({"command": "sleep 3"})),
    ]);
    let run = fixture.run(&[
        ("mission.md", b"Deliver out.txt cleanly."),
        ("initial-ledger.json", &ledger),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_playtime-task"))
        .current_dir(&run)
        .args(["--tool-backend", "in-place", "--endpoint", &server.endpoint])
        .args(["--model-lock", "model.lock.json"])
        .arg("--state-dir")
        .arg(fixture.0.join("state"))
        .arg("--workspace")
        .arg(fixture.checkout())
        .arg("--run-dir")
        .arg(&run)
        .args([
            "--request",
            "prompt.txt",
            "--wall-seconds",
            "2",
            "--environment-identity",
            "image@sha256:wall-limit-ledger",
            "--mission",
            "mission.md",
            "--ledger",
            "initial-ledger.json",
            "--structured-summary",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success(), "wall-limit turn must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("worker turn did not finish; no automatic replay"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved_ledger = read(&run.join("ledger.json"));
    assert_eq!(saved_ledger["items"][0]["id"], "L1");
    assert_eq!(saved_ledger["items"][0]["status"], "done");
    assert_eq!(
        saved_ledger["items"][0]["evidence"],
        json!(["file:out.txt"])
    );
    assert_eq!(saved_ledger["items"][1]["status"], "open");
    let summary = read(&run.join("long-work-summary.json"));
    assert_eq!(summary["in_force"]["done_ids"], json!(["L1"]));
    assert_eq!(summary["in_force"]["open_ids"], json!(["L2"]));
    assert_eq!(summary["observed_counts"]["files_written"], 1);
    assert_eq!(summary["ledger_events"].as_array().unwrap().len(), 1);
    let live = read(&run.join("live-progress.json"));
    assert_eq!(live["schema_version"], 1);
    assert!(live["model_calls"].as_u64().unwrap_or(0) >= 1);
    assert!(live["tool_calls"].as_u64().unwrap_or(0) >= 1);
    assert!(live["timing"]["tool_ms"].as_u64().unwrap_or(0) > 0);
    assert_eq!(
        live["timing"]["model_work_ms"].as_u64().unwrap()
            + live["timing"]["model_compaction_ms"].as_u64().unwrap()
            + live["timing"]["model_handoff_ms"].as_u64().unwrap()
            + live["timing"]["tool_ms"].as_u64().unwrap()
            + live["timing"]["wait_events_ms"].as_u64().unwrap()
            + live["timing"]["cleanup_ms"].as_u64().unwrap()
            + live["timing"]["harness_ms"].as_u64().unwrap(),
        live["timing"]["wall_ms"].as_u64().unwrap()
    );
    assert_eq!(live["ledger"]["done"], 1);
    assert_eq!(live["ledger"]["open"], 1);
    assert_eq!(live["ledger"]["total"], 2);
}

#[test]
fn worker_repair_turn_recovers_after_citing_nonzero_verification_ref() {
    let fixture = Fixture::new();
    let server = model(vec![
        // 1) Exploratory failing command (exit 1) -> first reference
        Step::Exec(json!({"command": "false"})),
        // 2) Passing check (exit 0) -> latest reference
        Step::Exec(json!({"command": "true"})),
        // 3) First draft accidentally cites the exploratory exit=1 ref
        Step::Answer(|first_ref| {
            json!({
                "status": "completed",
                "summary": "first draft cites exploratory false",
                "changes": ["none"],
                "verification": [{"evidence_ref": first_ref}],
                "remaining_work": [],
                "questions": [],
                "blockers": []
            })
            .to_string()
        }),
        // 4) Repair turn drops the failing ref and cites the passing check
        Step::AnswerLatest(|latest_ref| {
            json!({
                "status": "completed",
                "summary": "repaired report citing only passing check",
                "changes": ["none"],
                "verification": [{"evidence_ref": latest_ref}],
                "remaining_work": [],
                "questions": [],
                "blockers": []
            })
            .to_string()
        }),
    ]);
    let run = fixture.run(&[]);
    let output = fixture
        .task(
            &run,
            &server.endpoint,
            &[
                "--environment-identity",
                "image@sha256:worker-repair",
                "--repair-turns",
                "1",
            ],
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "repaired worker turn should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt = read(&run.join("worker-result.json"));
    assert_eq!(receipt["type"], "worker_finished");
    assert_eq!(receipt["status"], "completed");
    assert_eq!(receipt["repair_turns_used"], 1);
    assert_eq!(receipt["rejected"].as_array().unwrap().len(), 1);
    let rejection_detail = receipt["rejected"][0]["detail"].as_str().unwrap();
    assert!(
        rejection_detail.contains("exit_code=1"),
        "rejection detail must name offending non-zero ref: {rejection_detail}"
    );
    assert!(run.join("worker-report.raw.txt").is_file());
    assert!(run.join("worker-report.repair-1.raw.txt").is_file());
    let posts = server.posts();
    let repair_req = posts.last().unwrap().to_string();
    assert!(
        repair_req.contains("exit_code=1"),
        "repair prompt must name offending non-zero ref: {repair_req}"
    );
    let final_report = read(&run.join("worker-report.json"));
    assert_eq!(final_report["verification"].as_array().unwrap().len(), 1);
    assert_eq!(final_report["verification"][0]["exit_code"], 0);
}
