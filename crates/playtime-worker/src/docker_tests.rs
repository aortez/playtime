//! CPU fake-port tests of the production native adapter + real archive driver.
//! Commands remain JSON data; no shell, Docker, image or model is used.
use super::*;
use playtime_docker::transport::{Fault, Operation, Outcome as TransportOutcome, Transport};
use playtime_protocol::worker::{ControlId, WorkerKind};
use playtime_runner::docker::Profile;
use playtime_runner::{
    ArchiveQueries, Cancellation, DriverClock, DriverOptions, PreparedExecution,
};
use std::sync::atomic::{AtomicU32, Ordering};
#[path = "../../playtime-docker/tests/support/mod.rs"]
mod fake;
#[path = "../../playtime-ollama/tests/common/mod.rs"]
mod ollama;
#[path = "../../playtime-runner/tests/common/registered.rs"]
mod registered;
#[path = "../../playtime-strata/tests/support/mod.rs"]
mod strata_fixture;
use playtime_runner::docker::{StrataHost, StrataModel, strata_lock};
use strata_fixture::server::{Reply, Server};

#[derive(Clone, Copy, PartialEq)]
enum FaultCase {
    None,
    SecondCapture,
    ToolDeadline,
    CommandCap,
    DaemonLost,
    ChangedDaemon,
    CancelTool,
    CancelCapture,
    CancelPublication,
    LostOwner,
}
struct Port {
    fake: fake::Fake,
    private: PathBuf,
    archive: PathBuf,
    case: FaultCase,
    exports: AtomicU32,
    bridges: AtomicU32,
    cancellation: Cancellation,
}
#[async_trait::async_trait]
impl Transport for Port {
    async fn execute(
        &self,
        op: Operation,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> TransportOutcome {
        if let Operation::CreateVolume(p) | Operation::CreateContainer(p) = &op {
            let file = self.private.join(format!(
                "docker-{}-{}.json",
                match p.role {
                    playtime_docker::Role::Volume => "volume",
                    playtime_docker::Role::Holder => "holder",
                    playtime_docker::Role::Agent => "agent",
                },
                p.session.unwrap_or(0)
            ));
            let saved: serde_json::Value = serde_json::from_slice(
                &playtime_worker_control::read_private(&file, 32768).unwrap(),
            )
            .unwrap();
            assert_eq!(saved["proposal"], serde_json::to_value(p).unwrap());
            let prefix = &saved["intent"]["frontier"];
            let raw = std::fs::read(self.archive.join("events.jsonl")).unwrap();
            let bytes = prefix["committed_bytes"].as_u64().unwrap() as usize;
            assert_eq!(
                playtime_storage::sha256(&raw[..bytes]).as_str(),
                prefix["prefix_sha256"].as_str().unwrap()
            );
            let effect = saved["intent"]["effect"].as_u64().unwrap();
            assert!(
                raw[..bytes]
                    .split(|b| *b == b'\n')
                    .filter_map(|l| serde_json::from_slice::<serde_json::Value>(l).ok())
                    .any(
                        |e| (e["kind"] == "effect_intent" && e["data"]["effect_id"] == effect)
                            || (e["kind"] == "execution_v2"
                                && e["data"]["fact"]["kind"] == "effect_intent"
                                && e["data"]["fact"]["data"]["effect_id"] == effect)
                    )
            );
            self.fake.journal.proposals.lock().unwrap().push(p.clone());
        }
        if let Operation::Export { .. } = &op {
            let number = self.exports.fetch_add(1, Ordering::SeqCst) + 1;
            if self.case == FaultCase::SecondCapture && number == 2 {
                return fake::lost(Fault::Deadline);
            }
            if self.case == FaultCase::CancelCapture {
                // Export only after the stop is durable, so this capture
                // completes after the controller decided to stop. An aborted
                // capture loses the checkpoint.
                self.cancellation.cancel();
                let events = self.archive.join("events.jsonl");
                while !std::fs::read(&events)
                    .unwrap()
                    .windows(14)
                    .any(|w| w == b"\"stop_decided\"")
                {
                    if cancel.is_cancelled() {
                        return fake::lost(Fault::Cancelled);
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }
        if let Operation::Bridge { payload, .. } = &op {
            self.bridges.fetch_add(1, Ordering::SeqCst);
            match self.case {
                FaultCase::LostOwner => panic!("injected native effect owner loss"),
                FaultCase::ToolDeadline => return fake::lost(Fault::Deadline),
                FaultCase::CommandCap if self.bridges.load(Ordering::SeqCst) == 1 => {
                    // The command runs to the bridge's cap, then the bridge
                    // takes its slowest reap path: 10 ms, a second kill, 2 s.
                    let value: serde_json::Value = serde_json::from_slice(payload).unwrap();
                    let cap = value["limits"]["command_seconds"].as_f64().unwrap();
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs_f64(cap + 2.01)) => {}
                        _ = tokio::time::sleep_until(deadline) => return fake::lost(Fault::Deadline),
                        _ = cancel.cancelled() => return fake::lost(Fault::Cancelled),
                    }
                    return fake::response(
                        serde_json::json!({"stdout":"","stderr":"","exit_code":-9,"timed_out":true,"output_truncated":false,"duration_seconds":cap}),
                    );
                }
                FaultCase::DaemonLost => {
                    self.fake.state.lock().unwrap().available = false;
                    return fake::lost(Fault::Io);
                }
                FaultCase::ChangedDaemon => {
                    self.fake.state.lock().unwrap().changed = true;
                    return fake::lost(Fault::Io);
                }
                FaultCase::CancelTool => {
                    self.cancellation.cancel();
                    cancel.cancelled().await;
                    return fake::lost(Fault::Cancelled);
                }
                _ => (),
            }
            let value: serde_json::Value = serde_json::from_slice(payload).unwrap();
            if value["arguments"]["command"] == "bash /work/seeds/continuous-probe.sh" {
                return fake::response(
                    serde_json::json!({"stdout":"checked workspace evidence ".repeat(100),"stderr":"","exit_code":0,"timed_out":false,"output_truncated":false,"duration_seconds":0.0}),
                );
            }
            if value["arguments"]["timeout_seconds"] == 0.1 {
                return fake::response(
                    serde_json::json!({"stdout":"","stderr":"","exit_code":-9,"timed_out":true,"output_truncated":false,"duration_seconds":0.1}),
                );
            }
        }
        self.fake.execute(op, deadline, cancel).await
    }
}
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Clock;
impl DriverClock for Clock {
    fn now_ms(&self) -> u64 {
        boot_ms()
    }
    fn utc(&self) -> playtime_core::UtcTime {
        playtime_core::UtcTime::new("2026-10-18T00:00:00Z").unwrap()
    }
    fn idle(&mut self, _: u64, _: bool) {
        std::thread::sleep(Duration::from_millis(1));
    }
}
fn execute(
    case: FaultCase,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    execute_with(case, hooks, None)
}
/// With `live`, model requests go to this fake Ollama through the live port.
fn execute_with(
    case: FaultCase,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
    live: Option<ollama::Fake>,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    run(case, hooks, live, None)
}
/// With `recipe`, a live run freezes that catalog recipe instead of the smoke.
fn run(
    case: FaultCase,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
    live: Option<ollama::Fake>,
    recipe: Option<playtime_runner::docker::Recipe>,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    run_definition(
        case,
        hooks,
        live,
        recipe.map(|r| playtime_runner::docker::FrozenRecipe::current(r).unwrap()),
    )
}
fn run_definition(
    case: FaultCase,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
    live: Option<ollama::Fake>,
    definition: Option<playtime_runner::docker::FrozenRecipe>,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    run_native_definition(case, hooks, live, definition, false)
}
fn run_native_definition(
    case: FaultCase,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
    live: Option<ollama::Fake>,
    definition: Option<playtime_runner::docker::FrozenRecipe>,
    continuous: bool,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    run_native(
        case,
        hooks,
        live.map(LiveFake::Ollama),
        definition,
        continuous,
    )
}
/// The fake model a live run reaches.
enum LiveFake {
    Ollama(ollama::Fake),
    /// The Strata fixture server's endpoint and the process start it reports.
    Strata(String, u64),
}
const STRATA_FIXTURE: &str = "fixture-strata-gyro-m";
/// What a hold of the fixture server would have verified.
fn held(endpoint: &str, started: u64, root: &std::path::Path) -> StrataHost {
    StrataHost {
        target: None,
        profile: "fixture-gyro-m".into(),
        endpoint: endpoint.into(),
        started,
        verification: serde_json::json!({"host": strata_lock(STRATA_FIXTURE).unwrap().host}),
        live_lock: root.join("live-model.lock"),
    }
}
/// The live smoke against the Strata fixture server, frozen with the server
/// process it reports now.
fn run_strata(
    server: &Server,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    let started = server.state.lock().unwrap().status["started"]
        .as_u64()
        .unwrap();
    let live = LiveFake::Strata(server.endpoint.clone(), started);
    run_native(FaultCase::None, hooks, Some(live), None, false)
}
fn run_native(
    case: FaultCase,
    hooks: Option<Box<dyn playtime_runner::WriterHooks>>,
    live: Option<LiveFake>,
    definition: Option<playtime_runner::docker::FrozenRecipe>,
    continuous: bool,
) -> (Temp, Arc<Port>, playtime_runner::RunReport) {
    let is_live = live.is_some();
    let root = std::env::temp_dir().join(format!(
        "pt66-native-{}",
        Ownership::random_nonce().unwrap()
    ));
    playtime_worker_control::create_private_dir(&root).unwrap();
    let temp = Temp(root.clone());
    let archive = root.join("archive");
    let cancel = Cancellation::default();
    let port = Arc::new(Port {
        fake: fake::Fake {
            state: Mutex::new(fake::State::default()),
            journal: Arc::new(fake::Journal::default()),
        },
        private: root.clone(),
        archive: archive.clone(),
        case,
        exports: AtomicU32::new(0),
        bridges: AtomicU32::new(0),
        cancellation: cancel.clone(),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (engine, ready) = runtime.block_on(async {
        let engine = Engine::connect(port.clone(), fake::deadline(), CancellationToken::new())
            .await
            .unwrap();
        let ready = engine
            .readiness(
                playtime_runner::docker::IMAGE_LOCK,
                fake::deadline(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        (engine, ready)
    });
    let selection = playtime_docker::transport::Selection {
        executable: "/synthetic/docker".into(),
        socket: "/synthetic/socket".into(),
        executable_sha256: "a".repeat(64),
    };
    let host = playtime_runner::docker::LiveHost {
        target: None,
        endpoint: "http://model-host.local:11434".into(),
        addresses: vec!["192.0.2.10".parse().unwrap()],
        live_lock: root.join("live-model.lock"),
    };
    let daemon = engine.identity().clone();
    let profile = if continuous {
        NativeProfile::Continuous(Box::new(
            match (&live, definition) {
                (Some(LiveFake::Strata(endpoint, started)), Some(definition)) => {
                    let held = held(endpoint, *started, &root);
                    playtime_runner::docker::ContinuousProfile::freeze_strata_definition(
                        definition,
                        selection,
                        daemon,
                        STRATA_FIXTURE,
                        held,
                    )
                }
                _ => playtime_runner::docker::ContinuousProfile::freeze(selection, daemon, None),
            }
            .unwrap(),
        ))
    } else {
        NativeProfile::Memento(Box::new(
            match (&live, definition) {
                (Some(LiveFake::Strata(endpoint, started)), None) => {
                    let held = held(endpoint, *started, &root);
                    Profile::freeze_strata_live(selection, daemon, STRATA_FIXTURE, held)
                }
                (Some(LiveFake::Strata(endpoint, started)), Some(definition)) => {
                    let held = held(endpoint, *started, &root);
                    Profile::freeze_strata_definition(
                        definition,
                        selection,
                        daemon,
                        STRATA_FIXTURE,
                        held,
                    )
                }
                (Some(LiveFake::Ollama(_)), Some(definition)) => {
                    Profile::freeze_definition(definition, selection, daemon, host)
                }
                (Some(LiveFake::Ollama(_)), None) => Profile::freeze_live(selection, daemon, host),
                (None, _) => Profile::freeze(selection, daemon),
            }
            .unwrap(),
        ))
    };
    let run_id = playtime_core::RunId::new("synthetic-native").unwrap();
    let worker = playtime_runner::capture_demo_worker().unwrap();
    let prepared = match &profile {
        NativeProfile::Memento(p) => {
            playtime_runner::prepare_docker_with_inputs(&archive, run_id, p, worker, vec![])
        }
        NativeProfile::Continuous(p) => {
            playtime_runner::prepare_continuous_with_inputs(&archive, run_id, p, worker, vec![])
        }
    }
    .unwrap();
    let profile = EffectProfile::from(profile);
    let id = || ControlId::new("0123456789abcdef0123456789abcdef".into()).unwrap();
    let binding = Binding {
        service_id: id(),
        run_id: prepared.identity.run_id.clone(),
        manifest_sha256: prepared.identity.input_manifest.sha256.clone(),
        executable_sha256: playtime_storage::ArchiveReader::open(&archive, profile.storage.clone())
            .unwrap()
            .manifest()
            .worker
            .executable
            .sha256
            .clone(),
        grant_id: id(),
        worker_id: id(),
        invocation_id: id(),
        boot_id: id(),
        unit: "synthetic-native.service".into(),
        kind: if is_live {
            WorkerKind::DockerLive
        } else {
            WorkerKind::DockerScripted
        },
    };
    let journal = Arc::new(Journal {
        directory: root.clone(),
        binding,
        intent: Mutex::new(None),
        slot: Arc::new(tokio::sync::Semaphore::new(1)),
    });
    let owner = Ownership {
        service: "synthetic-service".into(),
        run: "synthetic-native".into(),
        grant: "synthetic-grant".into(),
        invocation: "synthetic-invocation".into(),
        nonce: Ownership::random_nonce().unwrap(),
        daemon: engine.identity().clone(),
    };
    let model = match live {
        Some(LiveFake::Ollama(transport)) => Model::Live(Box::new(
            Live::with_transport(
                Box::new(transport),
                profile.model.as_ref().and_then(LiveModel::ollama).unwrap(),
            )
            .unwrap(),
        )),
        // As at worker startup, the frozen server process is checked first.
        Some(LiveFake::Strata(..)) => {
            let model = profile.model.as_ref().and_then(LiveModel::strata).unwrap();
            runtime
                .block_on(strata_model(model, fake::deadline()))
                .unwrap()
        }
        None if continuous => Model::ContinuousScripted {
            work: profile.work_responses.clone().into(),
            summaries: profile.summary_responses.clone().into(),
        },
        None => Model::Scripted(profile.models.clone().into()),
    };
    let effects = NativeEffects {
        prepared: Some((ready, owner, journal, root, model)),
        profile,
        sender: None,
        receiver: None,
        chunks: None,
        active: None,
        retiring: false,
        inputs: VecDeque::new(),
        candidate: None,
    };
    let owned = PreparedExecution::acquire_docker(&archive, &prepared, Box::new(effects)).unwrap();
    let mut options = DriverOptions {
        cancellation: cancel.clone(),
        ..DriverOptions::default()
    };
    if case == FaultCase::CancelPublication {
        options.writer_hooks = Box::new(CancelPublication(cancel));
    }
    // The publication fault test's late write must outlast this wait, and an
    // ordinary fsync on a busy runner must not. Live tests only observe commits.
    if hooks.is_some() && !is_live {
        options.publication_wait = Duration::from_secs(1);
    }
    if let Some(hooks) = hooks {
        options.writer_hooks = hooks;
    }
    let report = owned.execute(&mut Clock, options).unwrap();
    (temp, port, report)
}
#[test]
fn continuous_native_port_keeps_one_agent_and_retains_late_capture_on_cancel() {
    for case in [FaultCase::None, FaultCase::CancelCapture] {
        let (temp, port, report) = run_native_definition(case, None, None, None, true);
        assert!(report.terminal_committed, "{:?}", report.diagnostics);
        assert!(report.result.as_ref().unwrap().last_capture.is_some());
        let queries = ArchiveQueries::offline(temp.0.join("archive"), Default::default()).unwrap();
        assert_eq!(queries.captures().unwrap().len(), 1);
        assert!(queries.checkpoints().unwrap().is_empty());
        assert!(
            queries.request_accounting().unwrap().by_purpose
                [&playtime_core::RequestPurpose::Compaction]
                .settled_calls
                >= 2
        );
        assert_eq!(port.exports.load(Ordering::SeqCst), 1);
        let proposals = port.fake.journal.proposals.lock().unwrap();
        let agents: Vec<_> = proposals
            .iter()
            .filter(|p| p.role == playtime_docker::Role::Agent)
            .collect();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].session, None);
        assert_eq!(port.fake.resources(), 0);
    }
}

#[test]
fn native_ports_use_real_controller_writer_and_durable_proposals() {
    let (temp, port, report) = execute(FaultCase::None, None);
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160);
    assert_eq!(result.usage.unknown_reserved_tokens, 0);
    assert_eq!(result.sessions_started, 2);
    assert_eq!(port.exports.load(Ordering::SeqCst), 2);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5);
    assert_eq!(port.fake.journal.proposals.lock().unwrap().len(), 4);
    assert!(port.fake.state.lock().unwrap().containers.is_empty());
    assert!(port.fake.state.lock().unwrap().volumes.is_empty());
    let archive = ArchiveQueries::offline(temp.0.join("archive"), Default::default()).unwrap();
    assert_eq!(archive.checkpoints().unwrap().len(), 2);
    assert_fresh_second_session(&records(&temp.0.join("archive")));
    assert!(
        report.confirmed.usage().content_bytes
            > playtime_storage::ArchiveReader::open(temp.0.join("archive"), Default::default())
                .unwrap()
                .manifest()
                .worker
                .executable
                .size_bytes
    );
}
#[test]
fn capture_failure_after_second_handoff_preserves_160_tokens_and_checkpoint_one() {
    let (temp, port, report) = execute(FaultCase::SecondCapture, None);
    assert!(report.terminal_committed);
    let result = report.result.unwrap();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::InfrastructureFailure
    );
    assert_eq!(result.usage.known_generated_tokens, 160);
    assert_eq!(result.last_checkpoint.unwrap().ordinal, 1);
    assert_eq!(
        result.cleanup,
        playtime_protocol::events::CleanupOutcome::Complete
    );
    assert!(port.fake.state.lock().unwrap().containers.is_empty());
    let archive = ArchiveQueries::offline(temp.0.join("archive"), Default::default()).unwrap();
    assert_eq!(archive.checkpoints().unwrap().len(), 1);
    let raw = std::fs::read_to_string(temp.0.join("archive/events.jsonl")).unwrap();
    assert!(raw.contains("Two sessions complete:"));
    assert!(!raw.contains("sessions/s2/checkpoint-index.json"));
}
#[test]
fn ambiguous_tools_and_daemon_loss_never_dispatch_another_model_or_tool() {
    for case in [
        FaultCase::ToolDeadline,
        FaultCase::DaemonLost,
        FaultCase::ChangedDaemon,
    ] {
        let (_temp, port, report) = execute(case, None);
        let result = report.result.unwrap();
        assert_eq!(
            result.reason,
            playtime_core::StopReason::InfrastructureFailure
        );
        assert_eq!(result.model_calls, 1);
        assert_eq!(port.bridges.load(Ordering::SeqCst), 1);
        if case != FaultCase::ToolDeadline {
            assert!(matches!(
                result.cleanup,
                playtime_protocol::events::CleanupOutcome::Failed { .. }
            ));
        }
    }
}
#[test]
fn command_running_to_its_cap_keeps_a_confirmed_bridge_timeout() {
    let (temp, port, report) = execute(FaultCase::CommandCap, None);
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5);
    let first = records(&temp.0.join("archive"))
        .into_iter()
        .find(|r| r.kind == "tool_result")
        .unwrap();
    assert_eq!(first.data["result"]["timed_out"], true);
}
#[test]
fn cancellation_during_tool_and_capture_retains_owner_until_bounded_cleanup() {
    for case in [FaultCase::CancelTool, FaultCase::CancelCapture] {
        let (temp, port, report) = execute(case, None);
        let result = report.result.unwrap();
        assert_eq!(result.reason, playtime_core::StopReason::Interrupted);
        // Either cancel publishes session 1's interrupted checkpoint before
        // cleanup removes its volume.
        assert_eq!(result.last_checkpoint.unwrap().ordinal, 1);
        let archive = ArchiveQueries::offline(temp.0.join("archive"), Default::default()).unwrap();
        assert_eq!(archive.checkpoints().unwrap().len(), 1);
        let raw = std::fs::read_to_string(temp.0.join("archive/events.jsonl")).unwrap();
        assert!(raw.contains("\"interrupted\":true"));
        assert!(port.fake.state.lock().unwrap().containers.is_empty());
        assert!(port.fake.state.lock().unwrap().volumes.is_empty());
        assert_eq!(port.fake.journal.proposals.lock().unwrap().len(), 3);
    }
}

struct CancelPublication(Cancellation);
impl playtime_runner::WriterHooks for CancelPublication {
    fn before(
        &mut self,
        c: &playtime_runner::CommitContext,
        _: &mut playtime_storage::ArchiveWriter,
    ) -> Result<()> {
        if c.checkpoint_effect.is_some() {
            self.0.cancel();
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    }
}
#[test]
fn cancellation_during_publication_keeps_receipt_and_does_not_start_session_two() {
    let (_temp, port, report) = execute(FaultCase::CancelPublication, None);
    assert_eq!(
        report.result.as_ref().unwrap().reason,
        playtime_core::StopReason::Interrupted
    );
    assert_eq!(report.result.unwrap().usage.known_generated_tokens, 96);
    assert_eq!(port.exports.load(Ordering::SeqCst), 1);
    assert!(report.confirmed.frontier().committed_sequence > 0);
    assert!(port.fake.state.lock().unwrap().containers.is_empty());
}
struct PublicationFault {
    count: u32,
    late: bool,
}
impl playtime_runner::WriterHooks for PublicationFault {
    fn before(
        &mut self,
        c: &playtime_runner::CommitContext,
        _: &mut playtime_storage::ArchiveWriter,
    ) -> Result<()> {
        if c.checkpoint_effect.is_some() {
            self.count += 1;
            if self.count == 2 {
                if self.late {
                    std::thread::sleep(Duration::from_secs(3));
                } else {
                    return Err(Error::Uncertain(
                        "injected second publication failure".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}
#[test]
fn native_publication_failure_and_late_receipt_keep_prior_frontier_and_original_writer() {
    for late in [false, true] {
        let (temp, port, report) = execute(
            FaultCase::None,
            Some(Box::new(PublicationFault { count: 0, late })),
        );
        assert!(!report.terminal_committed);
        assert_eq!(report.result.unwrap().usage.known_generated_tokens, 160);
        assert!(port.fake.state.lock().unwrap().containers.is_empty());
        let reader =
            playtime_storage::ArchiveReader::open(temp.0.join("archive"), Default::default())
                .unwrap();
        let snapshot = reader.live_snapshot(&report.confirmed).unwrap();
        assert_eq!(snapshot.inspection().checkpoints.len(), 1);
        if late {
            let pending = report
                .pending_publication
                .expect("late write owner retained");
            assert!(playtime_storage::WriterLock::try_acquire(temp.0.join("archive")).is_err());
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let receipt = loop {
                if let Some(r) = pending.poll() {
                    break r.unwrap();
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(
                reader
                    .live_snapshot(&receipt)
                    .unwrap()
                    .inspection()
                    .checkpoints
                    .len(),
                2
            );
        }
    }
}
#[test]
fn cumulative_capture_reservation_uses_confirmed_counts_and_exhausts_without_reset() {
    let (_temp, _port, report) = execute(FaultCase::None, None);
    let mut profile = Profile::freeze(
        playtime_docker::transport::Selection {
            executable: "/synthetic/docker".into(),
            socket: "/synthetic/socket".into(),
            executable_sha256: "a".repeat(64),
        },
        playtime_docker::DaemonIdentity {
            id: "synthetic".into(),
            name: "synthetic".into(),
            cli_version: "28".into(),
            server_version: "28".into(),
            api_version: "1.51".into(),
            kernel: "synthetic".into(),
        },
    )
    .unwrap();
    let usage = report.confirmed.usage();
    let first = capture_profile(&profile.clone().into(), &report.confirmed).unwrap();
    let actual: serde_json::Value = serde_json::to_value(&first).unwrap();
    assert_eq!(
        actual["remaining_references"],
        profile.storage.references - usage.references - 16
    );
    assert_eq!(
        actual["remaining_bytes"],
        profile.storage.verified_content_bytes
            - usage.content_bytes
            - profile.storage.manifest_bytes * 2
            - profile.capture.memory_bytes * 2
    );
    profile.storage.references = usage.references + 18;
    assert!(capture_profile(&profile.clone().into(), &report.confirmed).is_err());
    assert!(
        CaptureProfile::prepare(
            profile.capture.clone(),
            profile.resources.workspace_bytes,
            &profile.storage,
            ArchiveUsage::default()
        )
        .is_ok(),
        "a fresh zero would wrongly admit this capture"
    );
    profile.storage.references = u64::MAX;
    profile.storage.manifest_bytes = u64::MAX;
    assert!(
        capture_profile(&profile.clone().into(), &report.confirmed).is_err(),
        "overflow must reject"
    );
}

#[test]
fn lost_native_owner_cannot_replace_itself_or_replay_tools_and_keeps_proposals() {
    let (temp, port, report) = execute(FaultCase::LostOwner, None);
    let result = report.result.unwrap();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::InfrastructureFailure
    );
    assert_eq!(result.model_calls, 1);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 1);
    assert!(matches!(
        result.cleanup,
        playtime_protocol::events::CleanupOutcome::Failed { .. }
    ));
    assert_eq!(port.fake.journal.proposals.lock().unwrap().len(), 3);
    assert_eq!(
        std::fs::read_dir(&temp.0)
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("docker-"))
            .count(),
        3
    );
    assert_eq!(
        port.fake.state.lock().unwrap().containers.len(),
        2,
        "uncertainty is not cleanup evidence"
    );
}

/// Every resolved controller record, in archive order.
fn records(archive: &std::path::Path) -> Vec<playtime_protocol::observations::ControllerRecord> {
    sequenced_records(archive)
        .into_iter()
        .map(|(_, record)| record)
        .collect()
}
/// The same, with each record's archive sequence.
fn sequenced_records(
    archive: &std::path::Path,
) -> Vec<(u64, playtime_protocol::observations::ControllerRecord)> {
    let queries = ArchiveQueries::offline(archive, Default::default()).unwrap();
    let (mut after, mut records) = (0, vec![]);
    loop {
        let page = queries.history(after, 200, true).unwrap();
        for entry in page.entries {
            if let playtime_protocol::archive_queries::ArchiveFact::Observation {
                record: Some(record),
                ..
            } = entry.fact
            {
                records.push((entry.envelope.sequence.get(), record));
            }
        }
        if !page.has_more {
            return records;
        }
        after = page.next_after_sequence;
    }
}
/// Session two's first request (call 4) is a new conversation that ends with
/// exactly the memory delivered to it. The fake capture's memento is empty;
/// the service gate checks a real one.
fn assert_fresh_second_session(records: &[playtime_protocol::observations::ControllerRecord]) {
    let delivered = &records
        .iter()
        .find(|r| r.kind == "memory_received" && r.data["ordinal"] == 2)
        .unwrap()
        .data["memory"];
    let request = records
        .iter()
        .find(|r| r.kind == "model_request" && r.data["call"] == 4)
        .unwrap();
    let messages = request.data["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(
        messages
            .iter()
            .all(|m| matches!(m["role"].as_str(), Some("system" | "user")))
    );
    let memory = format!(
        "Memento status: {}\n{}",
        delivered["status"].as_str().unwrap(),
        delivered["content"].as_str().unwrap()
    );
    assert!(messages[1]["content"].as_str().unwrap().ends_with(&memory));
}
fn identity() -> Vec<playtime_ollama::HttpResponse> {
    ollama::metadata()
        .into_iter()
        .map(|v| ollama::response(200, serde_json::to_vec(&v).unwrap()))
        .collect()
}
/// The scripted smoke's five replies as native records: a thinking record,
/// then the final record with its tool calls, usage and durations.
fn native_records() -> Vec<[serde_json::Value; 2]> {
    let scenario: playtime_engine::simulation::Scenario =
        serde_json::from_slice(playtime_runner::docker::SCENARIO).unwrap();
    scenario
        .models
        .into_iter()
        .map(|model| {
            let playtime_engine::simulation::ModelEnding::Response(response) =
                model.completion.unwrap().outcome
            else {
                panic!("scripted smoke replies are responses")
            };
            let first = serde_json::json!({"model": "gpt-oss:20b", "done": false,
                "message": {"role": "assistant", "content": "", "thinking": "Working."}});
            let last = serde_json::json!({"model": "gpt-oss:20b", "message": response.message,
                "done": true, "done_reason": "stop", "eval_count": response.generated_tokens,
                "prompt_eval_count": 200, "total_duration": 900_000_000u64,
                "load_duration": 1_000_000u64, "prompt_eval_duration": 100_000_000u64,
                "eval_duration": 700_000_000u64});
            [first, last]
        })
        .collect()
}
fn native_replies() -> Vec<playtime_ollama::HttpResponse> {
    native_records()
        .into_iter()
        .map(|[first, last]| ollama::response(200, format!("{first}\n{last}\n")))
        .collect()
}
#[test]
fn registered_model_checks_each_dispatch_and_keeps_identity_settings_and_usage() {
    for drift in [false, true] {
        let selected = registered::qwen();
        let metadata = || {
            let id = &selected.summary.identity;
            vec![
                serde_json::json!({"version":id.backend_version}),
                serde_json::json!({"models":[{"name":id.name,"digest":id.digest}]}),
                selected.definition.clone(),
            ]
            .into_iter()
            .map(|v| ollama::response(200, serde_json::to_vec(&v).unwrap()))
            .collect::<Vec<_>>()
        };
        let mut pending = Vec::new();
        for (i, mut pair) in native_records().into_iter().enumerate() {
            if i == 0 || i == 3 {
                pending.extend(metadata());
            } // session start
            if drift && i == 1 {
                pending.extend([
                    ollama::response(200, br#"{"version":"0.32.3"}"#.to_vec()),
                    ollama::response(200, br#"{"models":[]}"#.to_vec()),
                    ollama::response(200, serde_json::to_vec(&selected.definition).unwrap()),
                ]);
                break;
            }
            pending.extend(metadata()); // immediately before inference
            for value in &mut pair {
                value["model"] = serde_json::json!(selected.summary.identity.name);
            }
            pending.push(ollama::response(200, format!("{}\n{}\n", pair[0], pair[1])));
        }
        let mut definition =
            playtime_runner::docker::FrozenRecipe::current(seeded_recipe()).unwrap();
        definition
            .select_registered_model(selected.clone())
            .unwrap();
        let mut settings = definition.model_settings().unwrap();
        settings.reasoning = playtime_protocol::api::RecipeReasoning::Off;
        definition.apply_model_settings(&settings).unwrap();
        let fake = ollama::Fake::new(pending);
        let seen = fake.seen.clone();
        let (temp, port, report) =
            run_definition(FaultCase::None, None, Some(fake), Some(definition));
        assert!(report.terminal_committed, "{:?}", report.diagnostics);
        let result = report.result.unwrap();
        // The controller already dispatched the native effect. Its existing
        // conservative accounting retains that allowance even when the adapter
        // subsequently refuses inference during its metadata check.
        assert_eq!(
            result.usage.unknown_reserved_tokens,
            if drift { 512 } else { 0 }
        );
        assert_eq!(
            result.usage.known_generated_tokens,
            if drift { 32 } else { 160 }
        );
        assert_eq!(
            result.reason,
            if drift {
                playtime_core::StopReason::InfrastructureFailure
            } else {
                playtime_core::StopReason::AgentFinished
            }
        );
        assert!(port.fake.state.lock().unwrap().containers.is_empty());
        assert!(port.fake.state.lock().unwrap().volumes.is_empty());
        let seen = seen.lock().unwrap();
        let chats: Vec<_> = seen
            .iter()
            .filter(|r| r.operation == playtime_ollama::Operation::Chat)
            .collect();
        assert_eq!(chats.len(), if drift { 1 } else { 5 });
        for r in chats {
            let body: serde_json::Value = serde_json::from_slice(r.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["model"], selected.summary.identity.name);
            assert_eq!(body["think"], false);
        }
        let records = records(&temp.0.join("archive"));
        assert_eq!(
            records
                .iter()
                .filter(|r| r.kind == "model_response")
                .count(),
            if drift { 1 } else { 5 }
        );
    }
}
/// A stream whose records arrive `gap` apart, as from a slow model.
fn slow_reply(records: Vec<serde_json::Value>, gap: Duration) -> playtime_ollama::HttpResponse {
    let body = futures_util::stream::unfold(records.into_iter(), move |mut rest| async move {
        let record = rest.next()?;
        tokio::time::sleep(gap).await;
        Some((Ok(format!("{record}\n").into_bytes()), rest))
    });
    playtime_ollama::HttpResponse {
        status: 200,
        content_encoding: None,
        body: Box::pin(body),
    }
}
#[test]
fn live_port_checks_identity_per_session_and_archives_raw_records_as_chunks() {
    let mut session_one = native_replies();
    let session_two = session_one.split_off(3);
    let fake = ollama::Fake::new(
        identity()
            .into_iter()
            .chain(session_one)
            .chain(identity())
            .chain(session_two),
    );
    let seen = fake.seen.clone();
    let (temp, port, report) = execute_with(FaultCase::None, None, Some(fake));
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160);
    assert_eq!(result.usage.unknown_reserved_tokens, 0);
    assert_eq!(result.sessions_started, 2);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5);
    // Each session start checks identity before that session's requests.
    use playtime_ollama::Operation::{Chat, Show, Tags, Version};
    let operations: Vec<_> = seen.lock().unwrap().iter().map(|r| r.operation).collect();
    assert_eq!(
        operations,
        [
            Version, Tags, Show, Chat, Chat, Chat, Version, Tags, Show, Chat, Chat
        ]
    );
    // Both raw records of every reply are archived ahead of its response.
    let records = records(&temp.0.join("archive"));
    let kinds: Vec<_> = records
        .iter()
        .map(|r| r.kind.as_str())
        .filter(|k| matches!(*k, "model_chunk" | "model_response"))
        .collect();
    assert_eq!(
        kinds,
        [
            "model_chunk",
            "model_chunk",
            "model_chunk",
            "model_response"
        ]
        .repeat(5)
    );
    assert!(
        records.iter().any(
            |r| r.kind == "model_chunk" && r.data["chunk"]["message"]["thinking"] == "Working."
        )
    );
    assert_fresh_second_session(&records);
    // Every request recorded timing, and nothing suggests contention.
    let run = ArchiveQueries::offline(temp.0.join("archive"), Default::default())
        .unwrap()
        .run()
        .unwrap();
    let contention = run.contention.unwrap();
    assert_eq!((contention.timed_requests, contention.possible), (5, false));
    assert_eq!(
        ArchiveQueries::offline(temp.0.join("archive"), Default::default())
            .unwrap()
            .checkpoints()
            .unwrap()
            .len(),
        2
    );
}
/// The live smoke's limits and texts as a catalog recipe, with two seeds.
fn seeded_recipe() -> playtime_runner::docker::Recipe {
    let scenario: playtime_engine::simulation::Scenario =
        serde_json::from_slice(playtime_runner::docker::LIVE_SCENARIO).unwrap();
    playtime_runner::docker::Recipe {
        id: "seeded".into(),
        name: "Seeded".into(),
        prompt: scenario.prompt,
        protocol: scenario.protocol,
        inventory: scenario.inventory,
        parameters: scenario.parameters,
        workspace_entries: 512,
        model: playtime_runner::docker::Sampling {
            thinking: "high".into(),
            temperature: 0.8,
            top_p: 0.95,
            top_k: 40,
            repeat_penalty: 1.0,
        },
        seeds: BTreeMap::from([
            ("ABOUT.txt".into(), "About these seeds.\n".into()),
            ("data/palette.json".into(), "[\"#205080\"]\n".into()),
        ]),
    }
}
#[test]
fn recipe_seeds_are_written_before_session_one_and_frozen_as_inputs() {
    let mut session_one = native_replies();
    let session_two = session_one.split_off(3);
    let fake = ollama::Fake::new(
        identity()
            .into_iter()
            .chain(session_one)
            .chain(identity())
            .chain(session_two),
    );
    let (temp, port, report) = run(FaultCase::None, None, Some(fake), Some(seeded_recipe()));
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5 + 2);
    // The first bridge calls write the seeds, once session 1's agent runs and
    // before the model's first tool call.
    let seen = port.fake.state.lock().unwrap().seen.clone();
    let agent = seen
        .iter()
        .position(|op| {
            matches!(op, Operation::CreateContainer(p)
                if p.role == playtime_docker::Role::Agent && p.session == Some(1))
        })
        .unwrap();
    let bridges: Vec<_> = seen
        .iter()
        .enumerate()
        .filter_map(|(index, op)| match op {
            Operation::Bridge { payload, .. } => Some((
                index,
                serde_json::from_slice::<serde_json::Value>(payload).unwrap(),
            )),
            _ => None,
        })
        .collect();
    assert!(bridges[0].0 > agent);
    for ((_, request), (path, content)) in bridges.iter().zip(&seeded_recipe().seeds) {
        assert_eq!(request["name"], "write_file");
        assert_eq!(request["arguments"]["path"], format!("seeds/{path}"));
        assert_eq!(request["arguments"]["content"], content.as_str());
        assert_eq!(request["arguments"]["append"], false);
    }
    let seeded = bridges.iter().filter(|(_, request)| {
        request["arguments"]["path"]
            .as_str()
            .is_some_and(|path| path.starts_with("seeds/"))
    });
    assert_eq!(seeded.count(), 2);
    // The archive's frozen configuration holds the recipe, seeds included.
    let archive = temp.0.join("archive");
    let reader =
        playtime_storage::ArchiveReader::open(&archive, playtime_storage::StorageLimits::default())
            .unwrap();
    let configuration = &reader.manifest().configuration;
    let frozen: Profile =
        serde_json::from_slice(&std::fs::read(archive.join(configuration.path.as_str())).unwrap())
            .unwrap();
    assert_eq!(frozen.recipe, Some(seeded_recipe()));
    assert_eq!(frozen.mode, playtime_core::RunMode::Experiment);
}
#[test]
fn tool_without_time_before_the_work_deadline_ends_at_the_wall_limit() {
    let mut recipe = seeded_recipe();
    recipe.seeds.clear();
    recipe.parameters.limits.wall_seconds = std::num::NonZeroU64::new(5).unwrap();
    // The first reply takes 2.5 s, so its tool call comes with less than the
    // 3 s return allowance left before the 5 s work deadline.
    let [first, last] = native_records().remove(0);
    let fake = ollama::Fake::new(
        identity()
            .into_iter()
            .chain([slow_reply(vec![first, last], Duration::from_millis(1250))]),
    );
    let (temp, port, report) = run(FaultCase::None, None, Some(fake), Some(recipe));
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::WallLimit,
        "{:?}",
        result.diagnostics
    );
    assert_eq!(
        result.cleanup,
        playtime_protocol::events::CleanupOutcome::Complete
    );
    // The model requested the tool, but nothing reached Docker.
    let records = records(&temp.0.join("archive"));
    assert!(records.iter().any(|r| r.kind == "tool_request"));
    assert!(!records.iter().any(|r| r.kind == "tool_result"));
    assert_eq!(port.bridges.load(Ordering::SeqCst), 0);
    assert!(port.fake.state.lock().unwrap().containers.is_empty());
}
#[test]
fn live_identity_change_at_session_start_stops_before_another_request() {
    let mut changed = identity();
    changed[1] = ollama::response(
        200,
        serde_json::to_vec(&serde_json::json!({"models":[{"name":"gpt-oss:20b",
            "digest":"0".repeat(64)}]}))
        .unwrap(),
    );
    let fake = ollama::Fake::new(
        identity()
            .into_iter()
            .chain(native_replies().into_iter().take(3))
            .chain(changed),
    );
    let seen = fake.seen.clone();
    let (temp, _port, report) = execute_with(FaultCase::None, None, Some(fake));
    let result = report.result.unwrap();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::InfrastructureFailure
    );
    assert_eq!(result.usage.known_generated_tokens, 96);
    let checkpoints = ArchiveQueries::offline(temp.0.join("archive"), Default::default())
        .unwrap()
        .checkpoints()
        .unwrap();
    assert_eq!(checkpoints[0].checkpoint.session_id.as_str(), "s1");
    let chats = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.operation == playtime_ollama::Operation::Chat)
        .count();
    assert_eq!(chats, 3, "no request after the identity change");
    assert!(
        !records(&temp.0.join("archive"))
            .iter()
            .any(|r| r.kind == "model_request" && r.data["call"] == 4)
    );
}
#[test]
fn live_partial_output_survives_a_cut_stream_and_usage_stays_unknown() {
    let partial = concat!(
        r#"{"model":"gpt-oss:20b","message":{"role":"assistant","content":"","thinking":"Plan"},"done":false}"#,
        "\n",
        r#"{"model":"gpt-oss:20b","message":{"role":"assistant","content":"Half"},"done":false}"#,
        "\n"
    );
    let fake = ollama::Fake::new(
        identity()
            .into_iter()
            .chain([ollama::response(200, partial)]),
    );
    let (temp, port, report) = execute_with(FaultCase::None, None, Some(fake));
    let result = report.result.unwrap();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::IncompleteModelResponse
    );
    assert_eq!(result.usage.known_generated_tokens, 0);
    assert_eq!(result.usage.unknown_reserved_tokens, 512);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 0);
    let chunks: Vec<_> = records(&temp.0.join("archive"))
        .into_iter()
        .filter(|r| r.kind == "model_chunk")
        .map(|r| r.data["chunk"].clone())
        .collect();
    // Both records arrived within one interval, so they share one chunk.
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0]["message"]["thinking"], "Plan");
    assert_eq!(chunks[0]["message"]["content"], "Half");
    assert_eq!(chunks[0]["records"], 2);
    // Without a terminal record, timing has only the latency seen here.
    assert_eq!(chunks[1]["observation"], "timing");
    assert!(chunks[1]["observed_ms"].is_u64() && chunks[1].get("total_duration").is_none());
}
struct Commits(Arc<Mutex<Vec<(u64, u64)>>>);
impl playtime_runner::WriterHooks for Commits {
    fn before(
        &mut self,
        c: &playtime_runner::CommitContext,
        _: &mut playtime_storage::ArchiveWriter,
    ) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .push((c.first_sequence, c.last_sequence));
        Ok(())
    }
}
#[test]
fn live_partial_output_is_committed_before_a_slow_response_finishes() {
    // The first reply thinks for 1.2 seconds before its terminal record.
    let mut replies = native_records().into_iter();
    let [_, last] = replies.next().unwrap();
    let thinking = |text: &str| {
        serde_json::json!({"model": "gpt-oss:20b", "done": false,
            "message": {"role": "assistant", "content": "", "thinking": text}})
    };
    let mut records: Vec<_> = ["one ", "two ", "three ", "four "].map(thinking).into();
    records.push(last);
    let mut later =
        replies.map(|[first, last]| ollama::response(200, format!("{first}\n{last}\n")));
    let session_one: Vec<_> = [slow_reply(records, Duration::from_millis(300))]
        .into_iter()
        .chain(later.by_ref().take(2))
        .collect();
    let fake = ollama::Fake::new(
        identity()
            .into_iter()
            .chain(session_one)
            .chain(identity())
            .chain(later),
    );
    let commits = Arc::new(Mutex::new(vec![]));
    let (temp, _port, report) = execute_with(
        FaultCase::None,
        Some(Box::new(Commits(commits.clone()))),
        Some(fake),
    );
    assert_eq!(
        report.result.unwrap().reason,
        playtime_core::StopReason::AgentFinished
    );
    let records = sequenced_records(&temp.0.join("archive"));
    let partial: Vec<u64> = records
        .iter()
        .filter(|(_, r)| {
            r.kind == "model_chunk" && r.data["call"] == 1 && r.data["chunk"]["done"] == false
        })
        .map(|(sequence, _)| *sequence)
        .collect();
    let response = records
        .iter()
        .find(|(_, r)| r.kind == "model_response" && r.data["call"] == 1)
        .unwrap()
        .0;
    // Half-second coalescing split the thinking, and the first part was already
    // committed, so readable, while the request was still running.
    assert!(partial.len() >= 2, "{partial:?}");
    let commits = commits.lock().unwrap();
    let committed_through = commits
        .iter()
        .find(|(first, last)| (*first..=*last).contains(&partial[0]))
        .unwrap()
        .1;
    assert!(committed_through < response, "{commits:?} {response}");
}

#[test]
fn parser_error_usage_reaches_archive_without_dispatching_the_rejected_call() {
    for measured in [None, Some(0), Some(405)] {
        let mut one = native_replies();
        let two = one.split_off(3);
        let mut error = serde_json::json!({"error":"error parsing tool call: invalid JSON"});
        if let Some(tokens) = measured {
            error["model"] = serde_json::json!(playtime_ollama::Profile::MODEL);
            error["done"] = serde_json::json!(true);
            error["done_reason"] = serde_json::json!("stop");
            error["playtime_error_usage"] = serde_json::json!(1);
            error["eval_count"] = serde_json::json!(tokens);
        }
        let fake = ollama::Fake::new(
            identity()
                .into_iter()
                .chain([ollama::response(200, format!("{error}\n").into_bytes())])
                .chain(one)
                .chain(identity())
                .chain(two),
        );
        let (temp, port, report) = execute_with(FaultCase::None, None, Some(fake));
        assert!(report.terminal_committed, "{:?}", report.diagnostics);
        let result = report.result.unwrap();
        assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
        assert_eq!(
            result.usage.known_generated_tokens,
            160 + measured.unwrap_or(0)
        );
        assert_eq!(result.usage.unknown_requests, u64::from(measured.is_none()));
        assert_eq!(result.usage.usage_complete, measured.is_some());
        assert_eq!(port.bridges.load(Ordering::SeqCst), 5);
        let records = records(&temp.0.join("archive"));
        assert_eq!(
            records
                .iter()
                .filter(|r| r.kind == "model_response")
                .count(),
            5
        );
        let error = records.iter().find(|r| r.kind == "model_error").unwrap();
        assert_eq!(error.data["error"]["kind"], "parse");
        if let Some(tokens) = measured {
            assert_eq!(
                error.data["request_usage"],
                serde_json::json!({"status":"known","generated_tokens":tokens})
            );
            assert!(records.iter().any(|r| r.kind == "model_chunk"
                && r.data["chunk"]["playtime_error_usage"] == 1
                && r.data["chunk"]["eval_count"] == tokens));
        }
        let totals = ArchiveQueries::offline(temp.0.join("archive"), Default::default())
            .unwrap()
            .request_accounting()
            .unwrap();
        assert_eq!(
            totals
                .by_purpose
                .values()
                .map(|p| p.usage.known_generated_tokens)
                .sum::<u64>(),
            160 + measured.unwrap_or(0)
        );
    }
}

/// The scripted smoke's replies as Strata streams: a little thinking, then the
/// reply's tool call, with its scripted usage. Like the server's, each call's
/// identity is unique in the conversation.
fn strata_streams() -> Vec<strata_fixture::Stream> {
    let scenario: playtime_engine::simulation::Scenario =
        serde_json::from_slice(playtime_runner::docker::SCENARIO).unwrap();
    scenario
        .models
        .into_iter()
        .enumerate()
        .map(|(reply, model)| {
            let playtime_engine::simulation::ModelEnding::Response(response) =
                model.completion.unwrap().outcome
            else {
                panic!("scripted smoke replies are responses")
            };
            let mut stream = strata_fixture::Stream::new();
            stream.item("reasoning", "Working.", "completed");
            for call in response.message["tool_calls"].as_array().unwrap() {
                let function = &call["function"];
                let name = function["name"].as_str().unwrap();
                stream.named(
                    "function_call",
                    name,
                    &function["arguments"].to_string(),
                    "completed",
                );
            }
            stream.terminal("completed");
            let generated = response.generated_tokens.unwrap();
            let usage = &mut stream.events.last_mut().unwrap()["response"]["usage"];
            usage["output_tokens"] = generated.into();
            usage["total_tokens"] = (200 + generated).into();
            rename_calls(&mut stream, &format!("reply{reply}_"));
            stream
        })
        .collect()
}
/// Prefixes every call identity in the stream, its output included.
fn rename_calls(stream: &mut strata_fixture::Stream, prefix: &str) {
    let rename = |item: &mut serde_json::Value| {
        if let Some(id) = item.get_mut("call_id") {
            *id = format!("{prefix}{}", id.as_str().unwrap()).into();
        }
    };
    for event in &mut stream.events {
        if let Some(item) = event.get_mut("item") {
            rename(item);
        }
        let output = event.pointer_mut("/response/output");
        output
            .and_then(|o| o.as_array_mut())
            .into_iter()
            .flatten()
            .for_each(rename);
    }
    stream.output.iter_mut().for_each(rename);
}
fn strata_replies() -> Vec<Reply> {
    strata_streams()
        .iter()
        .map(|s| Reply::Events(s.bytes()))
        .collect()
}
/// Each request's model chunks, in archive order.
fn strata_calls(
    records: &[playtime_protocol::observations::ControllerRecord],
) -> Vec<Vec<serde_json::Value>> {
    let mut calls = vec![];
    let mut chunks = vec![];
    for record in records {
        match record.kind.as_str() {
            "model_chunk" => chunks.push(record.data["chunk"].clone()),
            "model_response" | "model_error" => calls.push(std::mem::take(&mut chunks)),
            _ => {}
        }
    }
    calls
}
/// The text the deltas streamed into one message field.
fn streamed(deltas: &[serde_json::Value], field: &str) -> String {
    deltas
        .iter()
        .filter_map(|c| c["message"][field].as_str())
        .collect()
}
#[test]
fn strata_port_checks_its_server_process_and_records_deltas_and_each_call() {
    let server = Server::new(strata_replies());
    let (temp, port, report) = run_strata(&server, None);
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160);
    assert_eq!(result.usage.unknown_reserved_tokens, 0);
    assert_eq!(result.sessions_started, 2);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5);
    // Startup, each session start and each request check the server first.
    let check = ["/props", "/v1/status", "/settings"].map(String::from);
    let post = [&check[..], &["/v1/responses".into()]].concat();
    let expected = [
        &check[..],
        &check,
        &post,
        &post,
        &post,
        &check,
        &post,
        &post,
    ]
    .concat();
    assert_eq!(server.paths(), expected);
    for post in server.posts() {
        assert_eq!(post["model"], strata_fixture::MODEL);
        assert_eq!(post["temperature"], 0.6);
        assert_eq!(post["top_k"], 20);
        assert_eq!(post["reasoning"]["effort"], "medium");
    }
    let records = records(&temp.0.join("archive"));
    let calls = strata_calls(&records);
    assert_eq!(calls.len(), 5);
    for (chunks, stream) in calls.iter().zip(strata_streams()) {
        // Deltas arrive as messages the transcript renders, then one record
        // of the call itself.
        let (call, deltas) = chunks.split_last().unwrap();
        assert!(deltas.iter().all(|c| c["observation"] == "strata_deltas"));
        assert_eq!(streamed(deltas, "thinking"), "Working.");
        let function = &stream.output[1];
        let arguments: String = deltas
            .iter()
            .filter_map(|c| c["arguments"].as_array())
            .flatten()
            .inspect(|a| {
                assert_eq!(
                    (&a["item_id"], &a["name"]),
                    (&function["id"], &function["name"])
                )
            })
            .filter_map(|a| a["delta"].as_str())
            .collect();
        assert_eq!(arguments, function["arguments"].as_str().unwrap());
        assert_eq!(call["observation"], "strata_call");
        assert_eq!(call["remote"], "terminal_observed");
        assert_eq!(call["events"], stream.events.len());
        assert_eq!(call["received_bytes"], stream.bytes().len());
        assert!(call["observed_ms"].is_u64());
        // The terminal event keeps usage, timings and each item's identity and
        // size, but not the text the response records.
        let terminal = &call["terminal"];
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["usage"]["output_tokens"], 32);
        assert_eq!(terminal["timings"], serde_json::json!({"predicted_n": 40}));
        assert_eq!(
            terminal["response"]["output"],
            serde_json::json!([
                {"id": "item_0", "type": "reasoning", "status": "completed", "text_bytes": 8},
                {"id": "item_1", "type": "function_call", "status": "completed",
                 "call_id": function["call_id"], "name": function["name"],
                 "text_bytes": arguments.len()}
            ])
        );
    }
    assert!(
        records
            .iter()
            .filter(|r| r.kind == "model_response")
            .all(|r| r.data["response"]["message"]["thinking"] == "Working.")
    );
    assert_fresh_second_session(&records);
    // Strata reports none of Ollama's durations, so contention stays unknown.
    let run = ArchiveQueries::offline(temp.0.join("archive"), Default::default())
        .unwrap()
        .run()
        .unwrap();
    assert!(run.contention.is_none());
}
#[test]
fn a_saved_recipe_on_strata_writes_its_seeds_and_sends_its_sampling_and_caps() {
    let server = Server::new(strata_replies());
    let started = server.state.lock().unwrap().status["started"]
        .as_u64()
        .unwrap();
    // With two work turns a session, session 1's third reply, the agent's
    // end_session, answers the controller's handoff request instead.
    let mut recipe = seeded_recipe();
    recipe.parameters.limits.work_turns_per_session = std::num::NonZeroU32::new(2).unwrap();
    let definition = playtime_runner::docker::FrozenRecipe::current(recipe.clone()).unwrap();
    let live = LiveFake::Strata(server.endpoint.clone(), started);
    let (temp, port, report) =
        run_native(FaultCase::None, None, Some(live), Some(definition), false);
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160);
    // Two bridge calls write the seeds before the model's five tool calls.
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5 + 2);
    let records = records(&temp.0.join("archive"));
    let requests: Vec<_> = records
        .iter()
        .filter(|r| r.kind == "model_request")
        .collect();
    let handoffs: Vec<_> = requests.iter().map(|r| r.data["handoff"] == true).collect();
    assert_eq!(handoffs, [false, false, true, false, false]);
    // Each request, the handoff too, sends the recipe's sampling over the
    // lock's other settings, and the controller's response or handoff cap.
    let lock = strata_lock(STRATA_FIXTURE).unwrap().settings;
    let limits = &recipe.parameters.limits;
    let posts = server.posts();
    assert_eq!(posts.len(), requests.len());
    for (post, request) in posts.iter().zip(&requests) {
        assert_eq!(post["reasoning"]["effort"], "high");
        assert_eq!(
            (&post["temperature"], &post["top_p"], &post["top_k"]),
            (
                &serde_json::json!(0.8),
                &serde_json::json!(0.95),
                &serde_json::json!(40)
            )
        );
        assert_eq!(post["repetition_penalty"], 1.0);
        assert_eq!(post["min_p"], lock.min_p);
        assert_eq!(post["penalty_last_n"], lock.penalty_last_n);
        let cap = if request.data["handoff"] == true {
            limits.handoff_tokens.get()
        } else {
            limits.tokens_per_call.get()
        };
        assert_eq!(request.data["maximum_tokens"], cap);
        assert_eq!(post["max_output_tokens"], cap);
    }
    // The archive freezes the saved recipe on the Strata lock.
    let archive = temp.0.join("archive");
    let reader =
        playtime_storage::ArchiveReader::open(&archive, playtime_storage::StorageLimits::default())
            .unwrap();
    let configuration = &reader.manifest().configuration;
    let frozen: Profile =
        serde_json::from_slice(&std::fs::read(archive.join(configuration.path.as_str())).unwrap())
            .unwrap();
    assert_eq!(frozen.recipe, Some(recipe));
    assert_eq!(
        frozen.model.unwrap().strata().unwrap().lock_name,
        STRATA_FIXTURE
    );
}
#[test]
fn a_saved_continuous_recipe_on_strata_compacts_and_uses_summary_thinking() {
    use playtime_protocol::api::{CONTINUOUS_COMPACTION_V1, CompactionSettings, HarnessId};
    let work_reply = |reply: usize, prompt_tokens: u64, name: &str, args: &str| {
        let mut s = strata_fixture::Stream::new();
        s.item("reasoning", "Thinking.", "completed");
        s.named("function_call", name, args, "completed");
        s.terminal("completed");
        let usage = &mut s.events.last_mut().unwrap()["response"]["usage"];
        usage["input_tokens"] = prompt_tokens.into();
        usage["output_tokens"] = 32.into();
        usage["total_tokens"] = (prompt_tokens + 32).into();
        rename_calls(&mut s, &format!("c{reply}_"));
        Reply::Events(s.bytes())
    };
    let mut summary = strata_fixture::Stream::new();
    summary.item(
        "message",
        "Checked seed and wrote marker; ready to finish.",
        "completed",
    );
    summary.terminal("completed");
    {
        let usage = &mut summary.events.last_mut().unwrap()["response"]["usage"];
        usage["input_tokens"] = 1_400.into();
        usage["output_tokens"] = 24.into();
        usage["total_tokens"] = 1_424.into();
    }
    let big_content = "x".repeat(12_000);
    let write_args = serde_json::json!({"path": "note.txt", "content": big_content}).to_string();
    let server = Server::new(vec![
        work_reply(0, 2_000, "write_file", &write_args),
        work_reply(1, 20_000, "read_file", r#"{"path":"note.txt"}"#),
        Reply::Events(summary.bytes()),
        work_reply(
            2,
            2_500,
            "finish_run",
            r#"{"summary":"Compacted cleanly on Strata and finished."}"#,
        ),
    ]);
    let started = server.state.lock().unwrap().status["started"]
        .as_u64()
        .unwrap();
    let mut recipe = seeded_recipe();
    recipe.parameters.limits.context_tokens = std::num::NonZeroU64::new(32_768).unwrap();
    recipe.parameters.limits.tokens_per_call = std::num::NonZeroU64::new(4_096).unwrap();
    recipe.parameters.limits.generated_tokens = std::num::NonZeroU64::new(32_768).unwrap();
    let mut definition = playtime_runner::docker::FrozenRecipe::current(recipe).unwrap();
    definition
        .select_harness(&HarnessId::new(CONTINUOUS_COMPACTION_V1).unwrap())
        .unwrap();
    definition
        .apply_compaction_settings(&CompactionSettings {
            schema_version: 1,
            trigger_percent: 60,
            recent_exchanges: 1,
            summary_tokens: 2048,
            instructions: "Summarize progress concisely.".into(),
            allow_finish_run: true,
        })
        .unwrap();
    let live = LiveFake::Strata(server.endpoint.clone(), started);
    let (temp, _port, report) =
        run_native(FaultCase::None, None, Some(live), Some(definition), true);
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    let posts = server.posts();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::AgentFinished,
        "result={result:?}, posts={:?}",
        posts
            .iter()
            .map(|p| (p.get("tools").is_some(), p.get("reasoning")))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        posts.len(),
        4,
        "work -> work -> compaction summary -> finish_run"
    );
    assert_eq!(posts[0]["reasoning"]["effort"], "high");
    assert_eq!(posts[1]["reasoning"]["effort"], "high");
    // Compaction requests inherit the lock's summary_thinking (none), not work thinking.
    assert!(
        posts[2].get("reasoning").is_none() || posts[2]["reasoning"]["effort"] == "none",
        "expected summary thinking disabled, got {:?}",
        posts[2].get("reasoning")
    );
    assert_eq!(posts[3]["reasoning"]["effort"], "high");
    // Stage B1 pair-record extraction reads the Strata continuous archive cleanly.
    let bundle = playtime_storage::pair_records::extract_archive(temp.0.join("archive")).unwrap();
    assert_eq!(bundle.records.len(), 1);
    assert_eq!(bundle.records[0].kind, "compaction");
    assert_eq!(bundle.records[0].source.provider.as_deref(), Some("strata"));
    assert_eq!(
        bundle.records[0].source.agent.as_deref(),
        Some(CONTINUOUS_COMPACTION_V1)
    );
    assert_eq!(bundle.records[0].context.after_tokens, Some(2_500));
}
#[test]
fn strata_server_restart_stops_the_run_before_another_request() {
    let server = Server::new(strata_replies());
    {
        let mut state = server.state.lock().unwrap();
        let mut restarted = state.status.clone();
        restarted["started"] = serde_json::json!(101);
        state.statuses.insert(3, restarted);
    }
    let (temp, _port, report) = run_strata(&server, None);
    let result = report.result.unwrap();
    assert_eq!(
        result.reason,
        playtime_core::StopReason::InfrastructureFailure
    );
    assert_eq!(result.usage.known_generated_tokens, 96);
    assert_eq!(server.posts().len(), 3, "no request after the restart");
    let checkpoints = ArchiveQueries::offline(temp.0.join("archive"), Default::default())
        .unwrap()
        .checkpoints()
        .unwrap();
    assert_eq!(checkpoints[0].checkpoint.session_id.as_str(), "s1");
    assert!(
        !records(&temp.0.join("archive"))
            .iter()
            .any(|r| r.kind == "model_request" && r.data["call"] == 4)
    );
}
#[test]
fn strata_port_refuses_another_or_busy_server_process_before_it_begins() {
    // The synthetic lock is the one the fixture's metadata inspects to.
    let (lock, fixture) = (strata_lock(STRATA_FIXTURE).unwrap(), strata_fixture::lock());
    assert_eq!((lock.identity, lock.host), (fixture.identity, fixture.host));
    let server = Server::new([]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let root = std::env::temp_dir();
    for (started, in_flight, refusal) in [(99, 0, "Identity"), (100, 1, "Busy")] {
        server.state.lock().unwrap().status["activity"]["in_flight"] = in_flight.into();
        let held = held(&server.endpoint, started, &root);
        let model = StrataModel::freeze(STRATA_FIXTURE, held, 32768).unwrap();
        let error = runtime
            .block_on(strata_model(&model, fake::deadline()))
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("Strata model identity") && error.contains(refusal),
            "{error}"
        );
    }
    assert!(server.posts().is_empty());
}
#[test]
fn strata_partial_output_and_unknown_usage_stay_recorded() {
    // A stream cut before its message is done, and a whole one without usage.
    let mut cut = strata_fixture::Stream::new();
    cut.item("reasoning", "Plan", "completed");
    cut.item("message", "Half", "completed");
    let mut frames = cut.frames();
    frames.truncate(frames.len() - 3);
    let mut unmeasured = strata_streams().remove(0);
    unmeasured.events.last_mut().unwrap()["response"]["usage"] = serde_json::Value::Null;
    use playtime_core::StopReason::{IncompleteModelResponse, MissingTokenUsage};
    for (reply, reason, remote) in [
        (frames.concat(), IncompleteModelResponse, "uncertain"),
        (unmeasured.bytes(), MissingTokenUsage, "terminal_observed"),
    ] {
        let server = Server::new([Reply::Events(reply)]);
        let (temp, port, report) = run_strata(&server, None);
        let result = report.result.unwrap();
        assert_eq!(result.reason, reason);
        assert_eq!(result.usage.known_generated_tokens, 0);
        assert_eq!(result.usage.unknown_reserved_tokens, 512);
        assert_eq!(result.usage.unknown_requests, 1);
        assert_eq!(port.bridges.load(Ordering::SeqCst), 0);
        assert_eq!(server.posts().len(), 1);
        let calls = strata_calls(&records(&temp.0.join("archive")));
        let (call, deltas) = calls[0].split_last().unwrap();
        assert_eq!(call["observation"], "strata_call");
        assert_eq!(call["remote"], remote);
        if reason == IncompleteModelResponse {
            assert_eq!(streamed(deltas, "thinking"), "Plan");
            assert_eq!(streamed(deltas, "content"), "Half");
            assert!(call.get("terminal").is_none());
        } else {
            assert_eq!(streamed(deltas, "thinking"), "Working.");
            assert!(call["terminal"]["response"]["usage"].is_null());
        }
    }
}
#[test]
fn strata_partial_output_is_committed_before_a_slow_response_finishes() {
    // The first reply's frames arrive in four groups, 400 ms apart.
    let mut streams = strata_streams().into_iter();
    let frames = streams.next().unwrap().frames();
    let groups = frames
        .chunks(frames.len().div_ceil(4))
        .map(<[Vec<u8>]>::concat)
        .collect();
    let replies = [Reply::Paced(groups, Duration::from_millis(400))]
        .into_iter()
        .chain(streams.map(|s| Reply::Events(s.bytes())));
    let server = Server::new(replies);
    let commits = Arc::new(Mutex::new(vec![]));
    let (temp, _port, report) = run_strata(&server, Some(Box::new(Commits(commits.clone()))));
    assert_eq!(
        report.result.unwrap().reason,
        playtime_core::StopReason::AgentFinished
    );
    let records = sequenced_records(&temp.0.join("archive"));
    let partial: Vec<u64> = records
        .iter()
        .filter(|(_, r)| {
            r.kind == "model_chunk"
                && r.data["call"] == 1
                && r.data["chunk"]["observation"] == "strata_deltas"
        })
        .map(|(sequence, _)| *sequence)
        .collect();
    let response = records
        .iter()
        .find(|(_, r)| r.kind == "model_response" && r.data["call"] == 1)
        .unwrap()
        .0;
    // Half-second coalescing split the deltas, and the first part was already
    // committed, so readable, while the request was still running.
    assert!(partial.len() >= 2, "{partial:?}");
    let commits = commits.lock().unwrap();
    let committed_through = commits
        .iter()
        .find(|(first, last)| (*first..=*last).contains(&partial[0]))
        .unwrap()
        .1;
    assert!(committed_through < response, "{commits:?} {response}");
}
#[test]
fn strata_port_sends_nothing_more_after_a_request_that_may_still_run() {
    let mut stream = strata_fixture::Stream::new();
    stream.item("reasoning", "Thinking", "completed");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let root = std::env::temp_dir();
    // Cancelled by the user, or past its deadline, with the server still going.
    for cancelled in [true, false] {
        let server = Server::new([Reply::Stall(stream.bytes())]);
        let held = held(&server.endpoint, 100, &root);
        let model = StrataModel::freeze(STRATA_FIXTURE, held, 32768).unwrap();
        let mut strata = crate::strata::Strata::prepare(&model).unwrap();
        let (sender, received) = mpsc::channel();
        let cancel = CancellationToken::new();
        let wait = Duration::from_millis(300);
        let deadline = Instant::now() + if cancelled { wait * 30 } else { wait };
        let outcome = runtime.block_on(async {
            let stop = cancel.clone();
            let user = async move {
                if cancelled {
                    tokio::time::sleep(wait).await;
                    stop.cancel();
                }
            };
            let request = strata_fixture::request();
            let complete = strata.complete(1, &request, deadline, &cancel, &sender);
            tokio::join!(complete, user).0.unwrap()
        });
        match outcome {
            Outcome::ModelError(ModelFailure::Incomplete(_)) if cancelled => {}
            Outcome::ModelError(ModelFailure::Timeout(_)) if !cancelled => {}
            other => panic!("{other:?}"),
        }
        let chunks: Vec<_> = received.try_iter().map(|(_, chunk)| chunk).collect();
        assert_eq!(chunks[0]["message"]["thinking"], "Thinking");
        assert_eq!(chunks.last().unwrap()["remote"], "uncertain");
        let seen = server.paths().len();
        runtime.block_on(async {
            let later = Instant::now() + Duration::from_secs(5);
            let (request, fresh) = (strata_fixture::request(), CancellationToken::new());
            let again = strata.complete(2, &request, later, &fresh, &sender).await;
            assert!(
                again
                    .unwrap_err()
                    .to_string()
                    .contains("may still be running")
            );
            assert!(strata.verify(later, &fresh).await.is_err());
        });
        assert_eq!(
            server.paths().len(),
            seen,
            "nothing more reaches the server"
        );
    }
}
#[test]
fn strata_tool_parse_failure_is_retried_and_its_measured_usage_kept() {
    let mut broken = strata_fixture::Stream::new();
    broken.named("function_call", "exec", "{\"command\":", "completed");
    broken.terminal("completed");
    let replies = [Reply::Events(broken.bytes())]
        .into_iter()
        .chain(strata_replies());
    let server = Server::new(replies);
    let (temp, port, report) = run_strata(&server, None);
    assert!(report.terminal_committed, "{:?}", report.diagnostics);
    let result = report.result.unwrap();
    assert_eq!(result.reason, playtime_core::StopReason::AgentFinished);
    assert_eq!(result.usage.known_generated_tokens, 160 + 40);
    assert!(result.usage.usage_complete);
    assert_eq!(port.bridges.load(Ordering::SeqCst), 5);
    // The terminal event was seen, so the retry isn't fenced.
    assert_eq!(server.posts().len(), 6);
    let records = records(&temp.0.join("archive"));
    let error = records.iter().find(|r| r.kind == "model_error").unwrap();
    assert_eq!(error.data["error"]["kind"], "parse");
    assert_eq!(
        error.data["request_usage"],
        serde_json::json!({"status": "known", "generated_tokens": 40})
    );
    assert_eq!(
        strata_calls(&records)[0].last().unwrap()["remote"],
        "terminal_observed"
    );
}
