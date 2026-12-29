//! Integration tests for supervised Space Wars interactive stage sessions
//! (`playtime-stage-supervisor` + `SpacewarsWorkspace::execute_tool`).
//!
//! Each test runs against a dedicated fake `engine-client` script with its own
//! temp directory, PID log, and independent deadline.

#![cfg(target_os = "linux")]

use playtime_chat::spacewars::{SpacewarsTarget, SpacewarsWorkspace};
use playtime_engine::{Outcome, ToolRequest};
use serde_json::{Value, json};
use std::{
    fs,
    io::Cursor,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

fn supervisor_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_playtime-stage-supervisor"))
}

struct TestFixture {
    dir: PathBuf,
    notes: PathBuf,
    film_dir: PathBuf,
    argv_log: PathBuf,
    tmpdir_log: PathBuf,
    supervisor_pid_log: PathBuf,
    finish_log: PathBuf,
    fake_client: PathBuf,
    png_w: u32,
    png_h: u32,
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl TestFixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "playtime-stage-it-{tag}-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("spacewars-notes.md");
        let film_dir = dir.join("films");
        fs::create_dir_all(&film_dir).unwrap();

        let (png_w, png_h) = (64u32, 36u32);
        let img = image::RgbaImage::from_pixel(png_w, png_h, image::Rgba([30, 80, 140, 255]));
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        let valid_fixture = dir.join("valid-fixture.png");
        fs::write(&valid_fixture, &png_bytes).unwrap();
        let truncated_fixture = dir.join("truncated-24b.png");
        fs::write(&truncated_fixture, &png_bytes[..24]).unwrap();

        let argv_log = dir.join("stage-argv.log");
        let tmpdir_log = dir.join("session-tmpdir.log");
        let supervisor_pid_log = dir.join("supervisor.pid");
        let finish_log = dir.join("finish-dispatched.log");
        let fake_client = dir.join("fake-stage-client.py");

        fs::write(
            &fake_client,
            format!(
                r#"#!/usr/bin/env python3
import json, os, shutil, signal, subprocess, sys, time

def write_atomic(path, text):
    tmp = f"{{path}}.tmp.{{os.getpid()}}"
    with open(tmp, "w") as f:
        f.write(text)
    os.replace(tmp, path)

with open({argv_log:?}, "a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")

if "--stage-session-schema" in sys.argv:
    if os.environ.get("FAKE_SCHEMA_HANG_FILE"):
        write_atomic(os.environ["FAKE_SCHEMA_HANG_FILE"], f"{{os.getppid()}} {{os.getpid()}}\n")
        time.sleep(30)
    print(json.dumps({{"schema_version": 1, "ops": ["start", "step", "rewind", "finish", "close"]}}), flush=True)
    sys.exit(0)

if "--stage-session" not in sys.argv:
    sys.exit(2)

tmpdir = os.environ["TMPDIR"]
write_atomic({tmpdir_log:?}, tmpdir)
write_atomic({supervisor_pid_log:?}, f"{{os.getppid()}}\n")
snap_dir = os.path.join(tmpdir, "snaps")
os.makedirs(snap_dir, exist_ok=True)

def spawn_stubborn_grandchildren(pid_file, inherit_stdout=False, sole_separate_session=False):
    code = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)"
    stdout_opt = None if inherit_stdout else subprocess.DEVNULL
    if sole_separate_session:
        # B1.1 direct regression: ONLY a single separate-session orphan (no same-PGID child!).
        p = subprocess.Popen([sys.executable, "-c", code], start_new_session=True, stdin=subprocess.DEVNULL, stdout=stdout_opt, stderr=subprocess.DEVNULL)
        write_atomic(pid_file, f"{{p.pid}}\n")
        return
    p1 = subprocess.Popen([sys.executable, "-c", code], stdin=subprocess.DEVNULL, stdout=stdout_opt, stderr=subprocess.DEVNULL)
    p2 = subprocess.Popen([sys.executable, "-c", code], start_new_session=True, stdin=subprocess.DEVNULL, stdout=stdout_opt, stderr=subprocess.DEVNULL)
    p3 = subprocess.Popen([sys.executable, "-c", code], start_new_session=True, env={{}}, stdin=subprocess.DEVNULL, stdout=stdout_opt, stderr=subprocess.DEVNULL)
    write_atomic(pid_file, f"{{p1.pid}} {{p2.pid}} {{p3.pid}}\n")

tick = 0
reject_next_close = False
stale_on_next = False
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    if stale_on_next:
        stale_on_next = False
        print(json.dumps({{"schema_version": 1, "ok": False, "op": "request", "error": "in-flight stale error"}}), flush=True)
        continue
    op = req.get("op")
    req_id = req.get("request_id")
    base = {{"schema_version": 1, "op": op, "pid": os.getpid()}}
    if req_id is not None:
        base["request_id"] = req_id

    if op == "start":
        title = req.get("title", "")
        if title == "Unterminated EOF":
            sys.stdout.write(json.dumps({{**base, "ok": True, "sim_tick": 0}}))
            sys.stdout.flush()
            sys.exit(0)
        if title == "Reject Close Once":
            reject_next_close = True
        resp = {{**base, "ok": True, "sim_tick": 0, "sim_seconds": 0.0}}
        if req.get("snapshot"):
            dst = os.path.join(snap_dir, "frame-0.png")
            shutil.copyfile({valid_fixture:?}, dst)
            resp["snapshot_path"] = dst
        print(json.dumps(resp), flush=True)
    elif op == "step":
        label = req.get("label") or ""
        pid_file = os.path.join({dir:?}, f"gc-{{label or 'default'}}.pid")
        if label == "crash_inherit_stdout":
            spawn_stubborn_grandchildren(pid_file, inherit_stdout=True)
            os._exit(1)
        elif label == "sole_separate_session_orphan":
            spawn_stubborn_grandchildren(pid_file, inherit_stdout=False, sole_separate_session=True)
        elif label == "spawn_and_reply":
            spawn_stubborn_grandchildren(pid_file, inherit_stdout=False)
        elif label == "hang_for_cancel":
            spawn_stubborn_grandchildren(pid_file, inherit_stdout=True)
            time.sleep(30)
        elif label == "duplicate_step":
            tick += int(req.get("ticks") or 10)
            msg = json.dumps({{**base, "ok": True, "sim_tick": tick, "sim_seconds": tick / 60.0}})
            print(msg, flush=True)
            print(msg, flush=True)
            continue
        elif label == "wrong_request_id":
            tick += int(req.get("ticks") or 10)
            resp = {{**base, "ok": True, "sim_tick": tick, "request_id": (req_id or 0) + 999}}
            print(json.dumps(resp), flush=True)
            continue
        elif label == "in_flight_stale_on_next":
            # Reply cleanly to this step, then arm a flag so the NEXT incoming
            # request receives an uncorrelated stale error IN FLIGHT (after the
            # pre-dispatch unsolicited-stdout poll has already passed!).
            tick += int(req.get("ticks") or 10)
            stale_on_next = True
            print(json.dumps({{**base, "ok": True, "sim_tick": tick}}), flush=True)
            continue
        elif label == "delayed_uncorrelated_error":
            # Emit a valid reply first, then asynchronously emit a delayed stale
            # `op:"request"` error WITHOUT request_id across the next request boundary.
            tick += int(req.get("ticks") or 10)
            print(json.dumps({{**base, "ok": True, "sim_tick": tick}}), flush=True)
            import threading
            def emit_late():
                time.sleep(0.03)
                print(json.dumps({{"schema_version": 1, "ok": False, "op": "request", "error": "delayed stale error"}}), flush=True)
            threading.Thread(target=emit_late, daemon=True).start()
            continue
        elif label == "immediate_uncorrelated_error":
            print(json.dumps({{"schema_version": 1, "ok": False, "op": "request", "error": "uncorrelated error"}}), flush=True)
            continue
        elif label == "oversized_line":
            print(json.dumps({{**base, "ok": True, "pad": "x" * (1100 * 1024)}}), flush=True)
            continue
        elif label == "noisy_stderr":
            sys.stderr.write("E" * (40 * 1024) + "\n")
            sys.stderr.flush()

        tick += int(req.get("ticks") or 10)
        resp = {{**base, "ok": True, "sim_tick": tick, "sim_seconds": tick / 60.0}}
        if label == "truncated_png":
            dst = os.path.join(snap_dir, "trunc.png")
            shutil.copyfile({truncated_fixture:?}, dst)
            resp["snapshot_path"] = dst
        elif label == "symlink_dir_png":
            link_dir = os.path.join(tmpdir, "linked")
            if not os.path.lexists(link_dir):
                os.symlink({outside_dir:?}, link_dir)
            resp["snapshot_path"] = os.path.join(link_dir, "valid-fixture.png")
        elif label == "spoofed_snapshot_image":
            resp["snapshot_image"] = {{"width": 999, "height": 999, "bytes": 1, "sha256": "0" * 64}}
        print(json.dumps(resp), flush=True)
    elif op == "state":
        history = [
            {{"index": i, "start_tick": i * 6, "end_tick": (i + 1) * 6, "type": "hold", "summary": f"hold beat number {{i}} with extra narrative padding"}}
            for i in range(192)
        ]
        print(json.dumps({{
            **base,
            "ok": True,
            "sim_tick": tick,
            "sim_seconds": tick / 60.0,
            "history_len": len(history),
            "bookmarks": [{{"name": "bm0", "sim_tick": 0, "entry_count": 0}}],
            "history": history,
        }}), flush=True)
    elif op == "finish":
        with open({finish_log:?}, "a") as f:
            f.write(f"finish tick={{tick}} req_id={{req_id}}\n")
        if tick == 999:
            spawn_stubborn_grandchildren(os.path.join({dir:?}, "gc-finish-timeout.pid"), inherit_stdout=True)
            time.sleep(30)
        elif tick == 998:
            os._exit(2)
        elif tick == 997:
            print("not-json{{{{", flush=True)
            continue
        elif tick == 996:
            print(json.dumps({{**base, "ok": True, "op": "step"}}), flush=True)
            continue
        elif tick == 995:
            spawn_stubborn_grandchildren(os.path.join({dir:?}, "gc-finish-cancel.pid"), inherit_stdout=True)
            time.sleep(30)
        print(json.dumps({{**base, "ok": True, "sim_tick": tick, "film_result": {{"ok": True, "output_path": "/tmp/mock.mp4"}}}}), flush=True)
    elif op == "close":
        if reject_next_close:
            reject_next_close = False
            print(json.dumps({{**base, "ok": False, "error": "busy"}}), flush=True)
            continue
        # N2: Even if engine spoofs `snapshot_image` on close, Playtime must strip it.
        print(json.dumps({{**base, "ok": True, "snapshot_image": {{"sha256": "0" * 64}}}}), flush=True)
        break
    else:
        print(json.dumps({{**base, "ok": True, "sim_tick": tick}}), flush=True)
"#,
                argv_log = argv_log.to_string_lossy(),
                tmpdir_log = tmpdir_log.to_string_lossy(),
                supervisor_pid_log = supervisor_pid_log.to_string_lossy(),
                finish_log = finish_log.to_string_lossy(),
                dir = dir.to_string_lossy(),
                valid_fixture = valid_fixture.to_string_lossy(),
                truncated_fixture = truncated_fixture.to_string_lossy(),
                outside_dir = dir.to_string_lossy(),
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_client, fs::Permissions::from_mode(0o755)).unwrap();

        Self {
            dir,
            notes,
            film_dir,
            argv_log,
            tmpdir_log,
            supervisor_pid_log,
            finish_log,
            fake_client,
            png_w,
            png_h,
        }
    }

    fn workspace(&self, with_film_dir: bool) -> SpacewarsWorkspace {
        let target = SpacewarsTarget::Live {
            socket: self.dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: self.dir.join("missing-cli"),
            engine_agent: self.dir.join("missing-agent"),
            engine_client: self.fake_client.clone(),
            film_dir: with_film_dir.then(|| self.film_dir.clone()),
        };
        SpacewarsWorkspace::open(target, false, false, self.notes.clone())
            .unwrap()
            .with_stage_supervisor_bin(supervisor_bin())
    }
}

fn read_pids(pid_file: &Path, expected: usize) -> Vec<i32> {
    let raw = fs::read_to_string(pid_file)
        .unwrap_or_else(|e| panic!("expected grandchild pids at {}: {e}", pid_file.display()));
    let pids: Vec<i32> = raw
        .split_whitespace()
        .map(|tok| tok.parse::<i32>().unwrap())
        .collect();
    assert_eq!(pids.len(), expected, "unexpected recorded grandchild count");
    pids
}

fn assert_pids_dead(pid_file: &Path, expected: usize) {
    for pid in read_pids(pid_file, expected) {
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        assert!(
            !proc_path.exists(),
            "B1 regression: descendant pid {pid} survived teardown"
        );
    }
}

async fn wait_pids_dead(pid_file: &Path, expected: usize, timeout: Duration) {
    let pids = read_pids(pid_file, expected);
    let deadline = Instant::now() + timeout;
    loop {
        if pids
            .iter()
            .all(|pid| !PathBuf::from(format!("/proc/{pid}")).exists())
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "descendant pids {pids:?} survived autonomous supervisor teardown"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_pids_file(path: &Path, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path) {
            let parsed: Vec<i32> = raw
                .split_whitespace()
                .filter_map(|t| t.parse::<i32>().ok())
                .collect();
            if parsed.len() == expected {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected} parseable PIDs in {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn call_tool(
    ws: &mut SpacewarsWorkspace,
    arguments: Value,
    timeout: Duration,
    cancel: CancellationToken,
) -> Outcome {
    ws.execute_tool(
        &ToolRequest {
            name: "spacewars_stage_session".into(),
            arguments,
        },
        Instant::now() + timeout,
        cancel,
    )
    .await
}

#[tokio::test]
async fn live_stage_session_snapshots_compaction_close_and_constraints() {
    let fx = TestFixture::new("core");
    let mut ws = fx.workspace(true);

    // Schema query + playtime_constraints
    let Outcome::Tool(schema) = call_tool(
        &mut ws,
        json!({"get_schema": true}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool schema outcome");
    };
    assert_eq!(schema["ok"], true);
    assert_eq!(schema["data"]["schema_version"], 1);
    assert!(schema["data"]["playtime_constraints"].is_object());

    // Start with snapshot + no_narration
    let Outcome::ToolWithImages {
        result: started,
        images,
    } = call_tool(
        &mut ws,
        json!({
            "request": {"op": "start", "title": "Reject Close Once", "snapshot": true},
            "no_narration": true
        }),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected ToolWithImages on start(snapshot=true)");
    };
    assert_eq!(started["ok"], true);
    assert_eq!(started["source"], "live");
    let pid = started["pid"].as_u64().unwrap();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].width, Some(fx.png_w));
    assert_eq!(images[0].height, Some(fx.png_h));
    assert!(
        fx.dir
            .join("tool-images")
            .join(format!("{}.png", images[0].sha256))
            .is_file()
    );

    // N2: truncated PNG, symlinked ancestor dir, and engine-spoofed snapshot_image
    let Outcome::Tool(trunc) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 10, "label": "truncated_png"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on truncated PNG");
    };
    assert_eq!(trunc["ok"], true);
    assert_eq!(trunc["pid"], pid);
    assert!(trunc["snapshot_attach_error"].as_str().is_some());

    let Outcome::Tool(sym) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 10, "label": "symlink_dir_png"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on symlinked ancestor");
    };
    assert_eq!(sym["ok"], true);
    assert!(sym["snapshot_attach_error"].as_str().is_some());

    let Outcome::Tool(spoofed) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 10, "label": "spoofed_snapshot_image"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on spoofed snapshot_image");
    };
    assert_eq!(spoofed["ok"], true);
    assert!(
        spoofed.get("snapshot_image").is_none(),
        "engine-spoofed snapshot_image must be stripped"
    );

    // Noisy stderr (>32 KiB) must not block stdout or overflow stderr ring buffer
    let Outcome::Tool(noisy) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "noisy_stderr"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on noisy stderr");
    };
    assert_eq!(noisy["ok"], true);

    // B3: rejected close (extra fields OR recoverable engine ok=false) preserves active take
    let Outcome::Tool(bad_close_extra) = call_tool(
        &mut ws,
        json!({"request": {"op": "close", "snapshot": true}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on close with extra fields");
    };
    assert_eq!(bad_close_extra["ok"], false);
    assert!(ws.has_active_stage_session());

    let Outcome::Tool(bad_close_engine) = call_tool(
        &mut ws,
        json!({"request": {"op": "close"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on engine-rejected close");
    };
    assert_eq!(bad_close_engine["ok"], false);
    assert!(ws.has_active_stage_session());

    // N4: >16 KiB state compacted under 2400 B preserving ok, sim_tick, bookmarks, history_omitted
    let Outcome::Tool(state_res) = call_tool(
        &mut ws,
        json!({"request": {"op": "state"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on state");
    };
    assert_eq!(state_res["ok"], true);
    assert_eq!(state_res["pid"], pid);
    assert_eq!(state_res["sim_tick"], 35);
    assert_eq!(state_res["bookmarks"][0]["name"], "bm0");
    assert!(state_res["history_omitted"].as_u64().unwrap_or(0) > 0);
    assert!(serde_json::to_vec(&state_res).unwrap().len() <= 2400);

    // B1.1 direct regression: ONLY a single separate-session orphan (zero same-PGID child!)
    // must be discovered, kernel-verified, killed, and reaped on explicit `close`!
    let Outcome::Tool(orphan_step) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "sole_separate_session_orphan"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on sole_separate_session_orphan");
    };
    assert_eq!(orphan_step["ok"], true);
    let session_tmpdir = PathBuf::from(fs::read_to_string(&fx.tmpdir_log).unwrap());

    let Outcome::Tool(closed) = call_tool(
        &mut ws,
        json!({"request": {"op": "close"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on close");
    };
    assert_eq!(closed["ok"], true);
    assert!(
        closed.get("snapshot_image").is_none(),
        "N2: engine-spoofed snapshot_image on close must be stripped"
    );
    assert!(!ws.has_active_stage_session());
    assert_pids_dead(&fx.dir.join("gc-sole_separate_session_orphan.pid"), 1);
    assert!(
        !session_tmpdir.exists(),
        "owned session temp dir must be cleaned after confirmed teardown"
    );

    // Idempotent close when already closed
    let Outcome::Tool(closed2) = call_tool(
        &mut ws,
        json!({"request": {"op": "close"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on second close");
    };
    assert_eq!(closed2["ok"], true);

    let logged = fs::read_to_string(&fx.argv_log).unwrap();
    assert!(logged.contains("--stage-session-schema"));
    assert!(logged.contains("--stage-session"));
    assert!(logged.contains("--film-dir"));
    assert!(logged.contains("--film-no-narration"));
}

#[tokio::test]
async fn live_stage_session_b4_inherited_stdout_crash_wakes_immediately_and_reaps_descendants() {
    let fx = TestFixture::new("b4-crash");
    let mut ws = fx.workspace(true);

    let Outcome::Tool(started) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "B4 Crash"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(started["ok"], true);
    let session_tmpdir = PathBuf::from(fs::read_to_string(&fx.tmpdir_log).unwrap());

    let t0 = Instant::now();
    let Outcome::Tool(crash_res) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "crash_inherit_stdout"}}),
        Duration::from_secs(10),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on crash");
    };
    assert_eq!(crash_res["ok"], false);
    assert_eq!(crash_res["session_closed"], true);
    assert_eq!(crash_res["timed_out"], false);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "B4 regression: leader crash with inherited stdout took {:?} instead of waking immediately",
        t0.elapsed()
    );
    assert!(!ws.has_active_stage_session());
    assert_pids_dead(&fx.dir.join("gc-crash_inherit_stdout.pid"), 3);
    assert!(!session_tmpdir.exists());
}

#[tokio::test]
async fn live_stage_session_b2_duplicate_frame_request_id_mismatch_oversized_and_eof() {
    let fx = TestFixture::new("b2-sync");
    let mut ws = fx.workspace(true);

    // 1. Unterminated JSON at EOF
    let Outcome::Tool(eof_res) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Unterminated EOF"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on unterminated EOF");
    };
    assert_eq!(eof_res["ok"], false);
    assert_eq!(eof_res["session_closed"], true);
    assert!(!ws.has_active_stage_session());

    // 2. Duplicate same-op (`step`) frame rejected BEFORE dispatching `finish`!
    let Outcome::Tool(s1) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Dup Step"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(s1["ok"], true);
    let Outcome::Tool(step_dup) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 10, "label": "duplicate_step"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on first duplicate_step frame");
    };
    assert_eq!(step_dup["ok"], true);

    tokio::time::sleep(Duration::from_millis(30)).await;
    let Outcome::Tool(fin_rejected) = call_tool(
        &mut ws,
        json!({"request": {"op": "finish"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on pre-dispatch unsolicited stdout");
    };
    assert_eq!(fin_rejected["ok"], false);
    assert_eq!(fin_rejected["session_closed"], true);
    assert!(
        fin_rejected.get("export_outcome").is_none(),
        "pre-dispatch rejection must NOT dispatch finish or claim uncertain export"
    );
    assert!(
        !fx.finish_log.exists(),
        "B2 regression: finish was dispatched despite unsolicited queued stdout frame"
    );

    // 3. Mismatched `request_id` on same-op reply is rejected as protocol desync.
    let Outcome::Tool(s2) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Wrong Req ID"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(s2["ok"], true);
    let Outcome::Tool(bad_id) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "wrong_request_id"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on mismatched request_id");
    };
    assert_eq!(bad_id["ok"], false);
    assert_eq!(bad_id["session_closed"], true);
    assert!(
        bad_id["error"]
            .as_str()
            .unwrap()
            .contains("correlation mismatch")
    );
    assert!(!ws.has_active_stage_session());

    // 4a. Immediate uncorrelated `op:"request"` error WITHOUT `request_id` is rejected!
    let Outcome::Tool(s3) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Immediate Uncorrelated"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(s3["ok"], true);
    let Outcome::Tool(uncorr) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "immediate_uncorrelated_error"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on uncorrelated error");
    };
    assert_eq!(uncorr["ok"], false);
    assert_eq!(uncorr["session_closed"], true);
    assert!(
        uncorr["error"]
            .as_str()
            .unwrap()
            .contains("correlation mismatch")
    );

    // 4b. Actual delayed stale frame crossing request boundaries is rejected!
    let Outcome::Tool(s3b) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Delayed Stale Frame"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(s3b["ok"], true);
    let Outcome::Tool(step_ok) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "delayed_uncorrelated_error"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool ok on first step");
    };
    assert_eq!(step_ok["ok"], true);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let Outcome::Tool(stale_caught) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on delayed stale frame");
    };
    assert_eq!(stale_caught["ok"], false);
    assert_eq!(stale_caught["session_closed"], true);

    // 4c. Actual in-flight uncorrelated error synchronized with receipt of the NEXT request!
    let Outcome::Tool(s3c) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "In-Flight Stale"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(s3c["ok"], true);
    let Outcome::Tool(arm_ok) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "in_flight_stale_on_next"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool ok");
    };
    assert_eq!(arm_ok["ok"], true);
    let Outcome::Tool(inflight_err) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on in-flight stale reply");
    };
    assert_eq!(inflight_err["ok"], false);
    assert_eq!(inflight_err["session_closed"], true);
    assert!(
        inflight_err["error"]
            .as_str()
            .unwrap()
            .contains("correlation mismatch")
    );

    // 5. Oversized >1 MiB stdout frame is rejected and session torn down cleanly.
    let Outcome::Tool(s4) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Oversized Line"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on start");
    };
    assert_eq!(s4["ok"], true);
    let Outcome::Tool(huge) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "oversized_line"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool error on oversized line");
    };
    assert_eq!(huge["ok"], false);
    assert_eq!(huge["session_closed"], true);
    assert!(huge["error"].as_str().unwrap().contains("exceeded"));
}

#[tokio::test]
async fn live_stage_session_n1_finish_failures_and_active_cancellation() {
    let fx = TestFixture::new("n1-cancel");
    let mut ws = fx.workspace(true);

    // 1. Timeout during finish (+ stubborn grandchildren with inherited stdout killed)
    let Outcome::Tool(s) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Finish Timeout"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(s["ok"], true);
    let Outcome::Tool(st) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 999}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(st["ok"], true);
    let session_tmpdir = PathBuf::from(fs::read_to_string(&fx.tmpdir_log).unwrap());
    let t0 = Instant::now();
    let Outcome::Tool(fin_to) = call_tool(
        &mut ws,
        json!({"request": {"op": "finish"}}),
        Duration::from_millis(200),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool on finish timeout");
    };
    assert_eq!(fin_to["ok"], false);
    assert_eq!(fin_to["timed_out"], true);
    assert_eq!(fin_to["export_outcome"], "uncertain");
    assert_eq!(fin_to["session_closed"], true);
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert_pids_dead(&fx.dir.join("gc-finish-timeout.pid"), 3);
    assert!(!session_tmpdir.exists());

    // 2. Post-dispatch crash (EOF), malformed JSON, and op desync during finish all emit export_outcome="uncertain"
    for special_tick in [998u64, 997, 996] {
        let Outcome::Tool(s) = call_tool(
            &mut ws,
            json!({"request": {"op": "start", "title": format!("FinishErr-{special_tick}")}}),
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(s["ok"], true);
        let Outcome::Tool(st) = call_tool(
            &mut ws,
            json!({"request": {"op": "step", "ticks": special_tick}}),
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(st["ok"], true);
        let Outcome::Tool(fin_err) = call_tool(
            &mut ws,
            json!({"request": {"op": "finish"}}),
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Tool on finish transport error");
        };
        assert_eq!(fin_err["ok"], false);
        assert_eq!(
            fin_err["export_outcome"], "uncertain",
            "N1 regression for finish failure tick={special_tick}: {fin_err}"
        );
        assert_eq!(fin_err["session_closed"], true);
    }

    // 3. Active CancellationToken synchronized against fixture readiness during
    //    blocked `finish` emits export_outcome="uncertain" AND kills all 3 stubborn
    //    inherited-stdout descendants cleanly!
    let Outcome::Tool(s) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Finish Cancel"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(s["ok"], true);
    let Outcome::Tool(st) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 995}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(st["ok"], true);
    let fin_pid_file = fx.dir.join("gc-finish-cancel.pid");
    let cancel_fin = CancellationToken::new();
    let cancel_fin_clone = cancel_fin.clone();
    let fin_pid_watch = fin_pid_file.clone();
    tokio::spawn(async move {
        wait_for_pids_file(&fin_pid_watch, 3, Duration::from_secs(3)).await;
        cancel_fin_clone.cancel();
    });
    let Outcome::Tool(fin_cancel) = call_tool(
        &mut ws,
        json!({"request": {"op": "finish"}}),
        Duration::from_secs(10),
        cancel_fin,
    )
    .await
    else {
        panic!("expected Tool on cancelled finish");
    };
    assert_eq!(fin_cancel["ok"], false);
    assert_eq!(fin_cancel["export_outcome"], "uncertain");
    assert_eq!(fin_cancel["session_closed"], true);
    assert_pids_dead(&fin_pid_file, 3);

    // 4. Active CancellationToken synchronized against fixture readiness during
    //    blocked `step` kills stubborn descendants cleanly.
    let Outcome::Tool(s) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Step Cancel"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(s["ok"], true);
    let step_pid_file = fx.dir.join("gc-hang_for_cancel.pid");
    let cancel_step = CancellationToken::new();
    let cancel_step_clone = cancel_step.clone();
    let step_pid_watch = step_pid_file.clone();
    tokio::spawn(async move {
        wait_for_pids_file(&step_pid_watch, 3, Duration::from_secs(3)).await;
        cancel_step_clone.cancel();
    });
    let Outcome::Tool(step_cancel) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "hang_for_cancel"}}),
        Duration::from_secs(10),
        cancel_step,
    )
    .await
    else {
        panic!("expected Tool on cancelled step");
    };
    assert_eq!(step_cancel["ok"], false);
    assert_eq!(step_cancel["session_closed"], true);
    assert_pids_dead(&step_pid_file, 3);

    // 5. True mid-handshake cancellation (slow supervisor wrapper cancelled AFTER spawn
    //    and BEFORE accept completes) settles cleanly with zero residuals and zero zombies!
    let slow_sup = fx.dir.join("slow-supervisor.sh");
    let sup_ready = fx.dir.join("slow-sup-started.pid");
    fs::write(
        &slow_sup,
        format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$$\" > {ready:?}.tmp && mv {ready:?}.tmp {ready:?}\nsleep 0.3\nexec {real:?} \"$@\"\n",
            ready = sup_ready.to_string_lossy(),
            real = supervisor_bin().to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&slow_sup, fs::Permissions::from_mode(0o755)).unwrap();
    let mut hc_ws = SpacewarsWorkspace::open(
        SpacewarsTarget::Live {
            socket: fx.dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: fx.dir.join("missing-cli"),
            engine_agent: fx.dir.join("missing-agent"),
            engine_client: fx.fake_client.clone(),
            film_dir: Some(fx.film_dir.clone()),
        },
        false,
        false,
        fx.notes.clone(),
    )
    .unwrap()
    .with_stage_supervisor_bin(slow_sup);
    let mid_cancel = CancellationToken::new();
    let mid_cancel_tx = mid_cancel.clone();
    let sup_ready_watch = sup_ready.clone();
    tokio::spawn(async move {
        wait_for_pids_file(&sup_ready_watch, 1, Duration::from_secs(3)).await;
        mid_cancel_tx.cancel();
    });
    let Outcome::Tool(hc) = call_tool(
        &mut hc_ws,
        json!({"request": {"op": "start", "title": "Mid-Handshake Cancel"}}),
        Duration::from_secs(5),
        mid_cancel,
    )
    .await
    else {
        panic!("expected Tool on cancelled start");
    };
    assert_eq!(hc["ok"], false);
    assert!(
        hc_ws
            .cleanup(Instant::now() + Duration::from_secs(5))
            .await
            .is_empty()
    );
    wait_pids_dead(&sup_ready, 1, Duration::from_secs(3)).await;
    assert!(
        ws.cleanup(Instant::now() + Duration::from_secs(3))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn live_stage_session_cleanup_and_drop_kill_stubborn_grandchildren_and_missing_film_dir() {
    let fx = TestFixture::new("cleanup-drop");

    // 1. Explicit workspace.cleanup()
    let mut ws = fx.workspace(true);
    let Outcome::Tool(s1) = call_tool(
        &mut ws,
        json!({"request": {"op": "start", "title": "Cleanup Test"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(s1["ok"], true);
    let Outcome::Tool(st1) = call_tool(
        &mut ws,
        json!({"request": {"op": "step", "ticks": 5, "label": "spawn_and_reply"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(st1["ok"], true);
    let session_tmpdir_1 = PathBuf::from(fs::read_to_string(&fx.tmpdir_log).unwrap());
    let residuals = ws.cleanup(Instant::now() + Duration::from_secs(5)).await;
    assert!(residuals.is_empty(), "unexpected residuals: {residuals:?}");
    assert_pids_dead(&fx.dir.join("gc-spawn_and_reply.pid"), 3);
    assert!(!session_tmpdir_1.exists());

    // 2. Dropping SpacewarsWorkspace WITHOUT calling cleanup() triggers autonomous
    //    EOF-driven supervisor teardown + ECHILD reaping + temp dir cleanup, AND
    //    the non-signaling background reaper reaps the supervisor itself so its
    //    `/proc/<sup_pid>` entry disappears while the test parent stays alive (B1.5a)!
    let pid_file = fx.dir.join("gc-spawn_and_reply.pid");
    let _ = fs::remove_file(&pid_file);
    let _ = fs::remove_file(&fx.supervisor_pid_log);
    let session_tmpdir_2 = {
        let mut ws_drop = fx.workspace(true);
        let Outcome::Tool(s2) = call_tool(
            &mut ws_drop,
            json!({"request": {"op": "start", "title": "Drop Without Cleanup"}}),
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(s2["ok"], true);
        let Outcome::Tool(st2) = call_tool(
            &mut ws_drop,
            json!({"request": {"op": "step", "ticks": 5, "label": "spawn_and_reply"}}),
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(st2["ok"], true);
        PathBuf::from(fs::read_to_string(&fx.tmpdir_log).unwrap())
    };
    wait_pids_dead(&pid_file, 3, Duration::from_secs(3)).await;
    wait_pids_dead(&fx.supervisor_pid_log, 1, Duration::from_secs(3)).await;
    let wait_dir_deadline = Instant::now() + Duration::from_secs(3);
    while session_tmpdir_2.exists() && Instant::now() < wait_dir_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !session_tmpdir_2.exists(),
        "supervisor must clean up owned engine temp dir on parent disconnect"
    );

    // 2b. B1.5b/B1.6: Dropping a `get_schema=true` future mid-blocked-stdout
    //     preserves cleanup ownership on the workspace so `workspace.cleanup()`
    //     reaps both schema child and supervisor with zero residuals!
    let hang_schema_client = fx.dir.join("hang-schema-client.py");
    let hang_schema_pids = fx.dir.join("hang-schema.pid");
    fs::write(
        &hang_schema_client,
        format!(
            "#!/usr/bin/env python3\nimport os, time\ntmp = {p:?} + '.tmp'\nwith open(tmp, 'w') as f:\n    f.write(f'{{os.getppid()}} {{os.getpid()}}\\n')\nos.replace(tmp, {p:?})\ntime.sleep(30)\n",
            p = hang_schema_pids.to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&hang_schema_client, fs::Permissions::from_mode(0o755)).unwrap();
    let mut schema_ws = SpacewarsWorkspace::open(
        SpacewarsTarget::Live {
            socket: fx.dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: fx.dir.join("missing-cli"),
            engine_agent: fx.dir.join("missing-agent"),
            engine_client: hang_schema_client,
            film_dir: Some(fx.film_dir.clone()),
        },
        false,
        false,
        fx.notes.clone(),
    )
    .unwrap()
    .with_stage_supervisor_bin(supervisor_bin());
    {
        let fut = call_tool(
            &mut schema_ws,
            json!({"get_schema": true}),
            Duration::from_secs(10),
            CancellationToken::new(),
        );
        tokio::pin!(fut);
        let ready_wait = wait_for_pids_file(&hang_schema_pids, 2, Duration::from_secs(3));
        tokio::select! {
            _ = &mut fut => panic!("hanging schema query should not finish"),
            _ = ready_wait => {}
        }
        // Drop `fut` mid-blocked-stdout!
    }
    let schema_residuals = schema_ws
        .cleanup(Instant::now() + Duration::from_secs(5))
        .await;
    assert!(
        schema_residuals.is_empty(),
        "dropped schema future must be settled cleanly by workspace.cleanup(): {schema_residuals:?}"
    );
    wait_pids_dead(&hang_schema_pids, 2, Duration::from_secs(3)).await;

    // 3. Missing film_dir permits interactive exploration but rejects finish cleanly.
    let mut no_dir_ws = fx.workspace(false);
    let Outcome::Tool(s_no_dir) = call_tool(
        &mut no_dir_ws,
        json!({"request": {"op": "start", "title": "Explore Only"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(s_no_dir["ok"], true);
    let Outcome::Tool(f_no_dir) = call_tool(
        &mut no_dir_ws,
        json!({"request": {"op": "finish"}}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(f_no_dir["ok"], false);
    assert!(
        f_no_dir["error"]
            .as_str()
            .unwrap()
            .contains("SPACEWARS_FILM_DIR")
    );
    assert!(
        no_dir_ws
            .cleanup(Instant::now() + Duration::from_secs(5))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn stage_schema_validation_edge_cases_and_pending_cleanup_gating() {
    let fx = TestFixture::new("schema-edge-n6");
    let make_ws = |client: PathBuf, sup: PathBuf| {
        SpacewarsWorkspace::open(
            SpacewarsTarget::Live {
                socket: fx.dir.join("unused.sock"),
                training_remote: None,
                spacewars_cli: fx.dir.join("missing-cli"),
                engine_agent: fx.dir.join("missing-agent"),
                engine_client: client,
                film_dir: Some(fx.film_dir.clone()),
            },
            false,
            false,
            fx.notes.clone(),
        )
        .unwrap()
        .with_stage_supervisor_bin(sup)
    };

    // 1. Oversized schema output (> 256 KiB) is rejected explicitly (N3).
    let big_client = fx.dir.join("big-schema.py");
    fs::write(
        &big_client,
        "#!/usr/bin/env python3\nimport sys\nsys.stdout.write('{\"pad\":\"' + 'A'*300000 + '\"}\\n')\n",
    )
    .unwrap();
    fs::set_permissions(&big_client, fs::Permissions::from_mode(0o755)).unwrap();
    let mut big_ws = make_ws(big_client, supervisor_bin());
    let Outcome::Tool(big_res) = call_tool(
        &mut big_ws,
        json!({"get_schema": true}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(big_res["ok"], false);
    assert!(
        big_res["error"].as_str().unwrap_or("").contains("exceeded"),
        "expected overflow error, got: {big_res}"
    );
    assert!(big_res.get("cleanup_uncertain").is_none());

    // 2. Non-object JSON (`[1,2,3]`) is rejected explicitly (N3).
    let arr_client = fx.dir.join("arr-schema.py");
    fs::write(&arr_client, "#!/usr/bin/env python3\nprint('[1, 2, 3]')\n").unwrap();
    fs::set_permissions(&arr_client, fs::Permissions::from_mode(0o755)).unwrap();
    let mut arr_ws = make_ws(arr_client, supervisor_bin());
    let Outcome::Tool(arr_res) = call_tool(
        &mut arr_ws,
        json!({"get_schema": true}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(arr_res["ok"], false);
    assert!(
        arr_res["error"]
            .as_str()
            .unwrap_or("")
            .contains("JSON object"),
        "expected JSON object error, got: {arr_res}"
    );

    // 3. Invalid UTF-8 bytes are rejected strictly (no lossy replacement).
    let bad_utf8_client = fx.dir.join("bad-utf8-schema.py");
    fs::write(
        &bad_utf8_client,
        "#!/usr/bin/env python3\nimport sys\nsys.stdout.buffer.write(b'{\\xff\\xfe}')\n",
    )
    .unwrap();
    fs::set_permissions(&bad_utf8_client, fs::Permissions::from_mode(0o755)).unwrap();
    let mut utf8_ws = make_ws(bad_utf8_client, supervisor_bin());
    let Outcome::Tool(utf8_res) = call_tool(
        &mut utf8_ws,
        json!({"get_schema": true}),
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(utf8_res["ok"], false);
    assert!(
        utf8_res["error"]
            .as_str()
            .unwrap_or("")
            .contains("non-UTF-8"),
        "expected strict UTF-8 error, got: {utf8_res}"
    );

    // 4. N6: Pending cleanup in `pending_stage_cleanups` MUST block BOTH a
    //    subsequent `get_schema=true` AND an idempotent `close`!
    let release_flag = fx.dir.join("release-stub-supervisor");
    let launch_count_file = fx.dir.join("stub-launches.log");
    let stub_sup = fx.dir.join("stuck-cleanup-supervisor.py");
    let stub_script = r#"#!/usr/bin/env python3
import os, socket, sys, time
with open(__LAUNCHES__, "a") as lf:
    lf.write(f"{os.getpid()}\n")
args = sys.argv[1:]
sock_path = args[args.index("--control-sock") + 1]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall(b'{"event":"ready"}\n')
deadline = time.time() + 20.0
while not os.path.exists(__FLAG__) and time.time() < deadline:
    time.sleep(0.05)
try:
    s.sendall(b'{"event":"cleaned","confirmed":true,"leader_exited_early":false,"exit_code":0}\n')
except OSError:
    pass
s.close()
sys.exit(0)
"#
    .replace(
        "__LAUNCHES__",
        &serde_json::to_string(&launch_count_file.to_string_lossy().as_ref()).unwrap(),
    )
    .replace(
        "__FLAG__",
        &serde_json::to_string(&release_flag.to_string_lossy().as_ref()).unwrap(),
    );
    fs::write(&stub_sup, stub_script).unwrap();
    fs::set_permissions(&stub_sup, fs::Permissions::from_mode(0o755)).unwrap();

    let mut gated_ws = make_ws(fx.dir.join("unused-client"), stub_sup);
    let Outcome::Tool(first_schema) = call_tool(
        &mut gated_ws,
        json!({"get_schema": true}),
        Duration::from_millis(500),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(first_schema["ok"], false);
    assert_eq!(first_schema["cleanup_uncertain"], true);

    // Subsequent `get_schema=true` must be blocked WITHOUT spawning a second supervisor!
    let Outcome::Tool(second_schema) = call_tool(
        &mut gated_ws,
        json!({"get_schema": true}),
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(second_schema["ok"], false);
    assert_eq!(second_schema["cleanup_uncertain"], true);
    let launch_lines: Vec<String> = fs::read_to_string(&launch_count_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        launch_lines.len(),
        1,
        "N6 regression: second schema query launched a new supervisor despite pending cleanup"
    );

    // Idempotent `close` must ALSO report `ok: false, cleanup_uncertain: true`!
    let Outcome::Tool(idempotent_close) = call_tool(
        &mut gated_ws,
        json!({"request": {"op": "close"}}),
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(idempotent_close["ok"], false);
    assert_eq!(idempotent_close["cleanup_uncertain"], true);
    assert_eq!(idempotent_close["session_closed"], false);

    // Release the stub supervisor and verify cleanup settles cleanly.
    fs::write(&release_flag, b"go").unwrap();
    let residuals = gated_ws
        .cleanup(Instant::now() + Duration::from_secs(5))
        .await;
    assert!(
        residuals.is_empty(),
        "cleanup must settle once stub supervisor completes: {residuals:?}"
    );
}

#[tokio::test]
async fn generic_cli_commands_run_supervised_reaping_detached_grandchildren_on_timeout_and_drop() {
    let fx = TestFixture::new("generic-cli-b14a");

    // 1. Live `spacewars_film_play` passthrough (schema + render + temp cue-sheet deletion).
    let fake_client = fx.dir.join("fake-film-client.sh");
    let argv_log = fx.dir.join("argv.log");
    let script_path_log = fx.dir.join("script-path.log");
    fs::write(
        &fake_client,
        format!(
            "#!/usr/bin/env bash\n\
             echo \"$*\" > {:?}\n\
             if [[ \"$1\" == \"--film-schema\" ]]; then\n\
               echo '{{\"schema_version\":1,\"example\":{{\"title\":\"Ex\"}}}}'\n\
             elif [[ \"$1\" == \"--film\" ]]; then\n\
               echo \"$2\" > {:?}\n\
               test -f \"$2\" || exit 2\n\
               echo '{{\"schema_version\":1,\"ok\":true,\"output_path\":\"/tmp/fake.mp4\"}}'\n\
             else\n\
               exit 1\n\
             fi\n",
            argv_log.to_string_lossy(),
            script_path_log.to_string_lossy(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_client, fs::Permissions::from_mode(0o755)).unwrap();

    // Fake `spacewars-cli` that spawns a detached `setsid()` grandchild ignoring SIGTERM,
    // writes supervisor + leader + grandchild PIDs atomically, and hangs.
    let detached_cli = fx.dir.join("detached-cli.py");
    let timeout_pids = fx.dir.join("timeout-cli.pids");
    let drop_pids = fx.dir.join("drop-cli.pids");
    let write_detached_script = |path: &Path, pids_out: &Path| {
        let script = r#"#!/usr/bin/env python3
import os, signal, subprocess, sys, time
# Grandchild detaches into a new session (setsid) AND ignores SIGTERM!
gc = subprocess.Popen(
    [sys.executable, "-c", "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)"],
    start_new_session=True,
    stdin=subprocess.DEVNULL,
)
pid_path = __PIDS__
tmp = pid_path + ".tmp"
with open(tmp, "w") as f:
    f.write(f"{os.getppid()} {os.getpid()} {gc.pid}\n")
os.replace(tmp, pid_path)
# Leader exits quickly on SIGTERM while detached grandchild ignores SIGTERM!
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
time.sleep(30)
"#
        .replace(
            "__PIDS__",
            &serde_json::to_string(&pids_out.to_string_lossy().as_ref()).unwrap(),
        );
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_detached_script(&detached_cli, &timeout_pids);

    let mut ws = SpacewarsWorkspace::open(
        SpacewarsTarget::Live {
            socket: fx.dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: detached_cli.clone(),
            engine_agent: fx.dir.join("missing-agent"),
            engine_client: fake_client.clone(),
            film_dir: Some(fx.film_dir.clone()),
        },
        false,
        false,
        fx.notes.clone(),
    )
    .unwrap()
    .with_stage_supervisor_bin(supervisor_bin());

    let deadline = Instant::now() + Duration::from_secs(10);
    let Outcome::Tool(schema_res) = ws
        .execute_tool(
            &ToolRequest {
                name: "spacewars_film_play".into(),
                arguments: json!({"get_schema": true}),
            },
            deadline,
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(schema_res["ok"], true);
    assert_eq!(schema_res["data"]["schema_version"], 1);

    let Outcome::Tool(film_res) = ws
        .execute_tool(
            &ToolRequest {
                name: "spacewars_film_play".into(),
                arguments: json!({
                    "script": {"title": "Live Test", "beats": [{"type": "hold", "seconds": 1.0}]},
                    "fps": 60,
                    "no_narration": true
                }),
            },
            deadline,
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(film_res["ok"], true);
    assert_eq!(film_res["data"]["output_path"], "/tmp/fake.mp4");
    let logged_argv = fs::read_to_string(&argv_log).unwrap();
    assert!(logged_argv.contains("--film-dir"));
    assert!(logged_argv.contains("--film-json"));
    assert!(logged_argv.contains("--film-fps 60"));
    assert!(logged_argv.contains("--film-no-narration"));
    let temp_script = PathBuf::from(fs::read_to_string(&script_path_log).unwrap().trim());
    assert!(!temp_script.exists());

    // 2. B1.4a: Generic CLI timeout kills & reaps supervisor, leader, AND detached
    //    setsid() grandchild that ignores SIGTERM!
    let Outcome::Tool(timeout_res) = ws
        .execute_tool(
            &ToolRequest {
                name: "spacewars_status".into(),
                arguments: json!({}),
            },
            Instant::now() + Duration::from_millis(800),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(timeout_res["ok"], false);
    assert_eq!(timeout_res["timed_out"], true);
    assert!(
        timeout_res.get("cleanup_uncertain").is_none(),
        "supervised CLI timeout must confirm ECHILD cleanup: {timeout_res}"
    );
    wait_pids_dead(&timeout_pids, 3, Duration::from_secs(3)).await;

    // 3. B1.4a: Dropping a generic CLI future mid-flight retains ownership on
    //    `workspace.in_flight_oneshot` so `cleanup()` kills & reaps ALL 3 PIDs!
    let detached_drop_cli = fx.dir.join("detached-drop-cli.py");
    write_detached_script(&detached_drop_cli, &drop_pids);
    let mut drop_ws = SpacewarsWorkspace::open(
        SpacewarsTarget::Live {
            socket: fx.dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: detached_drop_cli,
            engine_agent: fx.dir.join("missing-agent"),
            engine_client: fake_client,
            film_dir: Some(fx.film_dir.clone()),
        },
        false,
        false,
        fx.notes.clone(),
    )
    .unwrap()
    .with_stage_supervisor_bin(supervisor_bin());
    {
        let req = ToolRequest {
            name: "spacewars_status".into(),
            arguments: json!({}),
        };
        let fut = drop_ws.execute_tool(
            &req,
            Instant::now() + Duration::from_secs(20),
            CancellationToken::new(),
        );
        tokio::pin!(fut);
        let ready = wait_for_pids_file(&drop_pids, 3, Duration::from_secs(3));
        tokio::select! {
            _ = &mut fut => panic!("hanging generic CLI should not finish before drop"),
            _ = ready => {}
        }
        // Drop `fut` mid-flight!
    }
    let residuals = drop_ws
        .cleanup(Instant::now() + Duration::from_secs(5))
        .await;
    assert!(
        residuals.is_empty(),
        "dropped generic CLI future must be reaped cleanly by workspace.cleanup(): {residuals:?}"
    );
    wait_pids_dead(&drop_pids, 3, Duration::from_secs(3)).await;
}

#[tokio::test]
async fn generic_cli_b1_completion_independent_of_stdout_eof_and_cap() {
    let fx = TestFixture::new("cli-b1-completion");
    let run_cli = |script_name: &str, body: &str| {
        let path = fx.dir.join(script_name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        SpacewarsWorkspace::open(
            SpacewarsTarget::Live {
                socket: fx.dir.join("unused.sock"),
                training_remote: None,
                spacewars_cli: path,
                engine_agent: fx.dir.join("missing-agent"),
                engine_client: fx.dir.join("missing-client"),
                film_dir: Some(fx.film_dir.clone()),
            },
            false,
            false,
            fx.notes.clone(),
        )
        .unwrap()
        .with_stage_supervisor_bin(supervisor_bin())
    };

    // Case 1: Closes stdout immediately, continues working 850ms, exits 0 -> MUST SUCCEED!
    let marker = fx.dir.join("early-eof-finished.flag");
    let mut ws1 = run_cli(
        "early-eof.py",
        &r#"#!/usr/bin/env python3
import os, sys, time
sys.stdout.write('{"done":"early-stdout"}\n')
sys.stdout.flush()
os.close(1)
time.sleep(0.85)
with open(__MARKER__, "w") as f:
    f.write("completed")
"#
        .replace(
            "__MARKER__",
            &serde_json::to_string(&marker.to_string_lossy().as_ref()).unwrap(),
        ),
    );
    let Outcome::Tool(r1) = ws1
        .execute_tool(
            &ToolRequest {
                name: "spacewars_status".into(),
                arguments: json!({}),
            },
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(r1["ok"], true, "B1 case 1 killed early-EOF CLI: {r1}");
    assert_eq!(r1["exit_code"], 0);
    assert_eq!(r1["data"]["done"], "early-stdout");
    assert!(
        marker.exists(),
        "B1 case 1: work after stdout EOF must finish before exit"
    );

    // Case 2: Writes > 128 KiB to stdout, continues working 600ms, exits 0 -> MUST SUCCEED!
    let big_marker = fx.dir.join("big-stdout-finished.flag");
    let mut ws2 = run_cli(
        "big-stdout.py",
        &r#"#!/usr/bin/env python3
import sys, time
sys.stdout.write("A" * (160 * 1024))
sys.stdout.flush()
time.sleep(0.6)
with open(__MARKER__, "w") as f:
    f.write("completed")
"#
        .replace(
            "__MARKER__",
            &serde_json::to_string(&big_marker.to_string_lossy().as_ref()).unwrap(),
        ),
    );
    let Outcome::Tool(r2) = ws2
        .execute_tool(
            &ToolRequest {
                name: "spacewars_status".into(),
                arguments: json!({}),
            },
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(r2["ok"], true, "B1 case 2 killed >128KiB CLI: {r2}");
    assert_eq!(r2["exit_code"], 0);
    assert!(
        big_marker.exists(),
        "B1 case 2: work after 128 KiB stdout cap must finish before exit"
    );

    // Case 3: Keeps stdout open until 600ms work finishes -> MUST SUCCEED!
    let mut ws3 = run_cli(
        "open-stdout.py",
        "#!/usr/bin/env python3\nimport sys, time\ntime.sleep(0.6)\nprint('{\"ok_work\":true}')\n",
    );
    let Outcome::Tool(r3) = ws3
        .execute_tool(
            &ToolRequest {
                name: "spacewars_status".into(),
                arguments: json!({}),
            },
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(r3["ok"], true, "B1 case 3 failed: {r3}");
    assert_eq!(r3["data"]["ok_work"], true);

    // Case 4: Closes stdout immediately, sleeps 300ms, writes diagnostic to stderr, exits 2 ->
    // MUST preserve full stderr diagnostic AND exit_code 2!
    let mut ws4 = run_cli(
        "late-stderr.py",
        "#!/usr/bin/env python3\nimport os, sys, time\nos.close(1)\ntime.sleep(0.3)\nsys.stderr.write('CRITICAL_LATE_DIAGNOSTIC_42\\n')\nsys.stderr.flush()\nsys.exit(2)\n",
    );
    let Outcome::Tool(r4) = ws4
        .execute_tool(
            &ToolRequest {
                name: "spacewars_status".into(),
                arguments: json!({}),
            },
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("expected Tool");
    };
    assert_eq!(r4["ok"], false);
    assert_eq!(r4["exit_code"], 2, "B1 case 4 lost exit code: {r4}");
    assert!(
        r4["error"]
            .as_str()
            .unwrap_or("")
            .contains("CRITICAL_LATE_DIAGNOSTIC_42"),
        "B1 case 4 lost late stderr diagnostic: {r4}"
    );
}
