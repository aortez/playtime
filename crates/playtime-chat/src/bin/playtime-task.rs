//! Noninteractive worker, read-only and contract invocations; inference ownership
//! stays in run-strata.py.
use clap::{Parser, ValueEnum};
use playtime_chat::{
    Result, contract, helper, inplace, lead,
    native::{Journal, Model, NativeEffects},
    native_project,
    readonly::{self, Role},
    runtime, worker,
};
use playtime_docker::{
    self as docker,
    project::{ProjectDirectory, ProjectLimits, ProjectWorkspace},
    transport::Cli,
};
use playtime_harness::Session;
use playtime_local::{PrivateDirectory, Token};
use playtime_strata::{Client, Endpoint, ModelLock};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{self, Write},
    net::Ipv4Addr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum ToolBackend {
    Docker,
    InPlace,
    Native,
}

#[derive(Parser)]
struct Args {
    #[arg(long, value_enum, default_value = "worker")]
    role: Role,
    #[arg(long)]
    output_contract: Option<PathBuf>,
    #[arg(long)]
    output_contract_sha256: Option<String>,
    #[arg(long)]
    request_sha256: Option<String>,
    #[arg(long)]
    evidence_property: Option<String>,
    #[arg(long, default_value_t = 0)]
    repair_turns: u32,
    #[arg(long)]
    caller_deadline_unix_ms: Option<u64>,
    #[arg(long, value_enum, default_value = "docker")]
    tool_backend: ToolBackend,
    #[arg(long)]
    native_policy: Option<PathBuf>,
    /// Where in-place tools run, such as a container image: an opaque identity
    /// that binds the session.
    #[arg(long)]
    environment_identity: Option<String>,
    #[arg(long)]
    describe_protocol: bool,
    #[arg(long)]
    check_inputs: bool,
    #[arg(long, default_value_t = 1)]
    protocol_version: u32,
    #[arg(long)]
    endpoint: Option<String>,
    /// The one private IPv4 address, besides loopback, that an in-place
    /// worker's endpoint may use, such as a container network's gateway.
    #[arg(long)]
    allow_private_endpoint: Option<Ipv4Addr>,
    #[arg(long)]
    model_lock: Option<PathBuf>,
    #[arg(long)]
    image_lock: Option<PathBuf>,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long)]
    run_dir: Option<PathBuf>,
    #[arg(long)]
    request: Option<PathBuf>,
    #[arg(long)]
    state_dir: Option<PathBuf>,
    #[arg(long)]
    worker_session: Option<String>,
    #[arg(long, default_value_t = worker::DEFAULT_WALL_SECONDS)]
    wall_seconds: u64,
    #[arg(long)]
    generated_tokens: Option<u64>,
    #[arg(long, default_value_t = worker::DEFAULT_TOKENS_PER_CALL)]
    tokens_per_call: u64,
    #[arg(long, default_value_t = worker::DEFAULT_MODEL_SECONDS)]
    model_seconds: u64,
    /// Optional per-command `exec` timeout in seconds (10..=600).
    #[arg(long)]
    command_seconds: Option<u64>,
    #[arg(long)]
    mission: Option<PathBuf>,
    #[arg(long)]
    rules: Option<PathBuf>,
    #[arg(long)]
    ledger: Option<PathBuf>,
    #[arg(long, default_value_t = false)]
    structured_summary: bool,
    #[arg(long)]
    trigger_percent: Option<u8>,
    #[arg(long)]
    recent_exchanges: Option<u8>,
    /// Private UTF-8 file containing a caller/supervisor-approved compaction summary
    /// to replace (on resume) or seed (on a fresh session) the worker's carried memory.
    #[arg(long)]
    summary_override: Option<PathBuf>,
    /// Private writable scratch directory for `--role helper` (disjoint from workspace).
    #[arg(long)]
    scratch_dir: Option<PathBuf>,
    /// Required claim ID(s) that `--role helper` must include in its claim-first report.
    #[arg(long = "expected-claim-id")]
    expected_claim_ids: Vec<String>,
    /// Private JSON file configuring helper seats for `--role lead`.
    #[arg(long)]
    helper_seats: Option<PathBuf>,
}

struct Events {
    file: File,
    bytes: usize,
}
async fn emit(log: &Arc<std::sync::Mutex<Events>>, value: Value) -> Result<()> {
    let log = log.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        let mut log = log.lock().map_err(|_| "worker event writer failed")?;
        if log.bytes + bytes.len() > 256 * 1024 * 1024 {
            return Err("worker event log exceeds 256 MiB".into());
        }
        log.file.write_all(&bytes)?;
        log.bytes += bytes.len();
        // The session journal supplies dispatch durability. This append retains
        // streamed diagnostics even if the caller is interrupted before return.
        io::stdout().write_all(&bytes)?;
        io::stdout().flush()?;
        Ok(())
    })
    .await?
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Worker,
    Readonly,
    Contract,
    Helper,
    Lead,
}

/// What a caller reads to tell whether an attempt reached the model: the admitted
/// inputs, the invocation record and the event log with its started event. Only
/// `record_invocation` makes one and `connect` needs one, so all of them are on
/// disk before the first model contact.
struct Recorded {
    log: Arc<std::sync::Mutex<Events>>,
}

async fn record_invocation(
    records: &PrivateDirectory,
    run_dir: &Path,
    kind: Kind,
    inputs: Option<(&[u8], &[u8])>,
    invoked: &Value,
    started: Value,
) -> Result<Recorded> {
    if let Some((contract, request)) = inputs {
        records.write_new("output-contract.json", contract)?;
        records.write_new("request.txt", request)?;
    }
    let (invoked_name, events_name) = match kind {
        Kind::Worker | Kind::Lead => ("worker-invoked.json", "worker-events.jsonl"),
        Kind::Helper => ("helper-invoked.json", "helper-events.jsonl"),
        Kind::Readonly | Kind::Contract => ("invocation.json", "invocation-events.jsonl"),
    };
    records.write_new(invoked_name, &serde_json::to_vec(invoked)?)?;
    let log = Arc::new(std::sync::Mutex::new(Events {
        file: OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(run_dir.join(events_name))?,
        bytes: 0,
    }));
    emit(&log, started).await?;
    Ok(Recorded { log })
}

/// Build the inference client and verify its endpoint, the first model contact.
async fn connect(
    _recorded: &Recorded,
    endpoint: Option<&str>,
    private: Option<Ipv4Addr>,
    lock: ModelLock,
    cancel: &CancellationToken,
) -> Result<Client> {
    let endpoint = endpoint.ok_or("missing endpoint")?;
    let endpoint = match private {
        Some(address) => Endpoint::parse_private(endpoint, address)?,
        None => Endpoint::parse(endpoint)?,
    };
    let mut client = Client::new(endpoint, lock, Default::default())?;
    client
        .verify(Instant::now() + Duration::from_secs(20), cancel)
        .await?;
    Ok(client)
}

/// What another Docker turn needs: each turn owns a new container.
struct DockerTools {
    engine: docker::Engine,
    ready: docker::ReadyImage,
    directory: Arc<ProjectDirectory>,
    limits: ProjectLimits,
    state: PathBuf,
    wall: u64,
    grant: &'static str,
}
impl DockerTools {
    async fn effects(&self, model: Arc<Mutex<Model>>) -> Result<worker::ProjectEffects> {
        let owner = docker::Ownership {
            service: "playtime-task".into(),
            run: format!("turn-{}", docker::Ownership::random_nonce()?),
            grant: self.grant.into(),
            invocation: docker::Ownership::random_nonce()?,
            nonce: docker::Ownership::random_nonce()?,
            daemon: self.engine.identity().clone(),
        };
        let (ready, directory, limits, state, wall) = (
            self.ready.clone(),
            self.directory.clone(),
            self.limits.clone(),
            self.state.clone(),
            self.wall,
        );
        let workspace = tokio::task::spawn_blocking(move || {
            ProjectWorkspace::new(
                ready,
                owner,
                directory,
                limits,
                docker::WorkDeadline::after(Duration::from_secs(wall))?,
                Arc::new(Journal(state)),
            )
        })
        .await??;
        Ok(worker::ProjectEffects::Docker(Box::new(NativeEffects {
            model,
            workspace,
            output_bytes: 16384,
            return_overhead: Duration::from_secs(1),
        })))
    }
}

enum TaskEffectsBackend {
    Standard(worker::EvidenceEffects<worker::ProjectEffects>),
    Lead(Box<lead::LeadEffects<worker::EvidenceEffects<worker::ProjectEffects>>>),
}

impl TaskEffectsBackend {
    fn evidence(&self) -> &worker::CommittedEvidence {
        match self {
            Self::Standard(inner) => inner.evidence(),
            Self::Lead(lead) => lead.inner.evidence(),
        }
    }

    fn set_project_effects(&mut self, next: worker::ProjectEffects) {
        match self {
            Self::Standard(inner) => inner.inner = next,
            Self::Lead(lead) => lead.inner.inner = next,
        }
    }
}

#[async_trait::async_trait]
impl runtime::Effects for TaskEffectsBackend {
    async fn execute(
        &mut self,
        effect: &playtime_engine::Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: tokio::sync::mpsc::Sender<Value>,
    ) -> playtime_engine::Outcome {
        match self {
            Self::Standard(inner) => inner.execute(effect, deadline, cancel, chunks).await,
            Self::Lead(lead) => lead.execute(effect, deadline, cancel, chunks).await,
        }
    }

    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        match self {
            Self::Standard(inner) => inner.cleanup(deadline).await,
            Self::Lead(lead) => lead.cleanup(deadline).await,
        }
    }
}

type TaskEffects = Arc<Mutex<TaskEffectsBackend>>;

/// Run one turn and forward its events. A failed event write cancels the turn
/// and is reported only after the driver's owned cleanup.
#[allow(clippy::too_many_arguments)]
async fn turn(
    session: Session,
    prompt: String,
    summary_override: Option<String>,
    wall_cap_seconds: Option<u64>,
    effects: TaskEffects,
    log: &Arc<std::sync::Mutex<Events>>,
    cancel: &CancellationToken,
    live_progress: Option<PathBuf>,
) -> Result<runtime::Completed> {
    let (tx, mut rx) = runtime::events();
    let mut task = tokio::spawn(runtime::run_turn_with_options(
        session,
        prompt,
        summary_override,
        wall_cap_seconds,
        effects,
        tx,
        cancel.clone(),
        live_progress,
    ));
    let mut output_error = None;
    let completed = loop {
        tokio::select! {
            event=rx.recv()=>if let Some(event)=event {
                if output_error.is_none() && let Err(error)=emit(log,json!({"schema_version":1,"type":"runtime","event":event})).await {cancel.cancel();output_error=Some(error);}
            } else {break task.await??;},
            result=&mut task=>{
                while let Some(event)=rx.recv().await {
                    if output_error.is_none() && let Err(error)=emit(log,json!({"schema_version":1,"type":"runtime","event":event})).await {cancel.cancel();output_error=Some(error);}
                }
                break result??;
            }
        }
    };
    match output_error {
        Some(error) => Err(error),
        None => Ok(completed),
    }
}

fn final_response(session: &Session) -> Result<(Value, String)> {
    let checkpoint = session.checkpoint().ok_or("missing completed checkpoint")?;
    let response = checkpoint
        .history
        .exchanges
        .last()
        .and_then(|exchange| exchange.messages.last())
        .filter(|message| message["role"] == "assistant")
        .and_then(|message| message["content"].as_str())
        .ok_or("missing final worker response")?;
    Ok((json!(checkpoint.completed_turn), response.to_owned()))
}

/// Receipts that report repair turns say whether one ran and keep what it rejected.
fn repairs(reported: bool, rejected: &[Value], mut value: Value) -> Value {
    if reported {
        value["repair_turns_used"] = rejected.len().into();
        if !rejected.is_empty() {
            value["rejected"] = rejected.to_vec().into();
        }
    }
    value
}

async fn run(args: Args, cancel: CancellationToken) -> Result<()> {
    if args.protocol_version != worker::PROTOCOL {
        return Err("unsupported worker protocol".into());
    }
    let read_only = args.role.is_readonly();
    let is_helper = args.role.is_helper();
    let is_lead = args.role.is_lead();
    if args.describe_protocol {
        let mut description = if is_helper {
            helper::capability()
        } else if is_lead {
            lead::capability()
        } else if read_only {
            readonly::capability()
        } else {
            json!({"protocol":"playtime-worker","version":worker::PROTOCOL,"roles":["worker"],"report":"worker-report-v1","continuation":"completed-session-only","caller_deadline":"unix-ms-v1", "readonly_invocation":readonly::capability(), "contract_invocation":contract::capability()})
        };
        if !is_helper && !is_lead {
            description["tools"] = match args.tool_backend {
                ToolBackend::Docker if read_only => native_project::CAPABILITY,
                ToolBackend::Docker => "project-docker-v1",
                ToolBackend::InPlace => inplace::CAPABILITY,
                ToolBackend::Native => native_project::CAPABILITY,
            }
            .into();
            description["tool_backends"] = if read_only {
                json!({"in-place":inplace::CAPABILITY,"native":native_project::CAPABILITY})
            } else {
                json!({"docker":"project-docker-v1","in-place":inplace::CAPABILITY,
                    "native":native_project::CAPABILITY})
            };
            description["native_policy_schema"] = 1.into();
            description["native_helper_sha256"] = native_project::helper_sha256().into();
        }
        if let Some(path) = &args.model_lock {
            let lock: ModelLock = serde_json::from_slice(&std::fs::read(path)?)?;
            lock.validate()?;
            let transport = match lock.identity.service {
                playtime_strata::Service::Strata => None,
                playtime_strata::Service::Basalt => Some("basalt-responses-v1"),
                playtime_strata::Service::LlamaServer => Some("llama-chat-completions-v1"),
            };
            if let Some(transport) = transport {
                description["transport"] = transport.into();
                if !read_only && !is_helper && !is_lead {
                    description["readonly_invocation"]["transport"] = transport.into();
                    description["contract_invocation"]["transport"] = transport.into();
                }
            }
        }
        println!("{description}");
        return Ok(());
    }
    let kind = if is_helper {
        Kind::Helper
    } else if is_lead {
        Kind::Lead
    } else if read_only {
        Kind::Readonly
    } else if args.output_contract.is_some() {
        Kind::Contract
    } else {
        Kind::Worker
    };
    match kind {
        Kind::Readonly => {
            if !matches!(
                args.tool_backend,
                ToolBackend::Native | ToolBackend::InPlace
            ) || args.worker_session.is_some()
                || args.output_contract.is_none()
                || args.output_contract_sha256.is_none()
                || args.request_sha256.is_none()
            {
                return Err("read-only roles need native or in-place tools, output contract/hash and request hash; fresh invocations only".into());
            }
        }
        Kind::Contract => {
            if args.output_contract_sha256.is_none() || args.request_sha256.is_none() {
                return Err(
                    "worker contract invocations need the output contract hash and request hash"
                        .into(),
                );
            }
        }
        Kind::Worker => {
            if args.output_contract_sha256.is_some() || args.request_sha256.is_some() {
                return Err("structured output inputs require an output contract or an explicit read-only role".into());
            }
        }
        Kind::Helper => {
            if args.tool_backend != ToolBackend::InPlace
                || args.scratch_dir.is_none()
                || args.worker_session.is_some()
                || args.output_contract.is_some()
                || args.output_contract_sha256.is_some()
                || args.request_sha256.is_some()
            {
                return Err("helper role requires --tool-backend in-place and --scratch-dir; fresh invocations only, without output contracts".into());
            }
        }
        Kind::Lead => {
            if args.tool_backend != ToolBackend::InPlace
                || args.helper_seats.is_none()
                || args.output_contract.is_some()
                || args.output_contract_sha256.is_some()
                || args.request_sha256.is_some()
            {
                return Err("lead role requires --tool-backend in-place and --helper-seats, without output contracts".into());
            }
        }
    }
    if kind != Kind::Helper && (args.scratch_dir.is_some() || !args.expected_claim_ids.is_empty()) {
        return Err("--scratch-dir and --expected-claim-id belong to --role helper".into());
    }
    if kind != Kind::Lead && args.helper_seats.is_some() {
        return Err("--helper-seats belongs to --role lead".into());
    }
    for claim_id in &args.expected_claim_ids {
        if !playtime_protocol::helper::is_valid_identifier(
            claim_id,
            playtime_protocol::helper::MAX_CLAIM_ID_BYTES,
        ) {
            return Err(format!("invalid --expected-claim-id {claim_id:?}").into());
        }
    }
    if kind != Kind::Contract && args.evidence_property.is_some() {
        return Err("evidence resolution belongs to worker contract invocations".into());
    }
    if matches!(kind, Kind::Readonly | Kind::Helper)
        && (args.mission.is_some()
            || args.rules.is_some()
            || args.ledger.is_some()
            || args.summary_override.is_some())
    {
        return Err(
            "pinned mission/rules/ledger and summary override belong to worker, lead, or contract invocations"
                .into(),
        );
    }
    if args.repair_turns > contract::MAX_REPAIR_TURNS {
        return Err("at most one repair turn is supported".into());
    }
    let caller_deadline = args
        .caller_deadline_unix_ms
        .map(contract::CallerDeadline::new)
        .transpose()?;
    let workspace = args.workspace.ok_or("missing workspace")?.canonicalize()?;
    let run_dir = args
        .run_dir
        .ok_or("missing run directory")?
        .canonicalize()?;
    let request = args.request.ok_or("missing request")?.canonicalize()?;
    let model_path = args.model_lock.ok_or("missing model lock")?;
    if (args.tool_backend == ToolBackend::Native
        && (args.image_lock.is_some() || args.native_policy.is_none()))
        || (args.tool_backend == ToolBackend::Docker
            && (args.native_policy.is_some() || args.image_lock.is_none()))
    {
        return Err("select Docker with --image-lock or native with --native-policy; no mixed backend configuration".into());
    }
    let in_place = args.tool_backend == ToolBackend::InPlace;
    if in_place != args.environment_identity.is_some()
        || (in_place && (args.image_lock.is_some() || args.native_policy.is_some()))
    {
        return Err("select in-place tools with --environment-identity and neither --image-lock nor --native-policy; no mixed backend configuration".into());
    }
    if let Some(address) = args.allow_private_endpoint
        && (!in_place || !address.is_private())
    {
        return Err(
            "--allow-private-endpoint takes one private IPv4 address, for in-place tools only"
                .into(),
        );
    }
    let image_path = args.image_lock;
    let state = args.state_dir.unwrap_or(
        PathBuf::from(std::env::var_os("HOME").ok_or("HOME required")?)
            .join(".local/state/playtime-chat"),
    );
    PrivateDirectory::open(&state, true)?;
    let records = PrivateDirectory::open(&run_dir, false)
        .map_err(|error| format!("worker run directory {}: {error}", run_dir.display()))?;
    let _run_lease = records.try_lock()?;
    let artifacts = run_dir.join("artifacts");
    let artifact_directory = PrivateDirectory::open(&artifacts, true)?;
    if !artifact_directory.names()?.is_empty() {
        return Err("worker artifacts must start empty".into());
    }
    let prompt = String::from_utf8(playtime_local::read_private(
        &request,
        playtime_engine::chat::MAX_USER_BYTES as u64,
    )?)?;
    if prompt.trim().is_empty() {
        return Err("empty worker assignment".into());
    }
    if let Some(expected) = &args.request_sha256 {
        readonly::check_digest(prompt.as_bytes(), expected)?;
    }
    let contract_path = args.output_contract.map(|p| p.canonicalize()).transpose()?;
    let contract = contract_path
        .as_ref()
        .map(|path| {
            readonly::Contract::parse(
                playtime_local::read_private(path, readonly::MAX_CONTRACT as u64)?,
                args.output_contract_sha256
                    .as_deref()
                    .ok_or("missing contract hash")?,
            )
        })
        .transpose()?;
    // The caller's contract describes the resolved result; read-only roles keep
    // their plain contract and version-one workers have none.
    let (contract, spec) = match (kind, contract) {
        (Kind::Contract, Some(contract)) => (
            None,
            Some(contract::Spec::new(
                contract,
                args.evidence_property.clone(),
            )?),
        ),
        (_, contract) => (contract, None),
    };
    let resume = args.worker_session.is_some();
    let session_id = args.worker_session.unwrap_or(format!(
        "{}-{}",
        match kind {
            Kind::Readonly => "ptr",
            Kind::Contract => "ptc",
            Kind::Worker => "ptw",
            Kind::Helper => "pth",
            Kind::Lead => "ptl",
        },
        Token::generate()?.expose()
    ));
    match kind {
        Kind::Worker => worker::session_id(&session_id)?,
        Kind::Lead => lead::session_id(&session_id)?,
        Kind::Contract => contract::session_id(&session_id)?,
        Kind::Readonly | Kind::Helper => (),
    }
    let session_path = state.join(&session_id);
    if resume && !session_path.join("config.json").exists() {
        return Err("saved worker session unavailable; no automatic fresh fallback".into());
    }
    let mission_path = args.mission.map(|p| p.canonicalize()).transpose()?;
    let rules_path = args.rules.map(|p| p.canonicalize()).transpose()?;
    let ledger_path = args.ledger.map(|p| p.canonicalize()).transpose()?;
    let summary_override_path = args
        .summary_override
        .map(|p| p.canonicalize())
        .transpose()?;
    let summary_override = match &summary_override_path {
        Some(path) => {
            let text = String::from_utf8(playtime_local::read_private(
                path,
                playtime_engine::chat::MAX_SUMMARY_OVERRIDE_BYTES as u64,
            )?)?;
            if text.trim().is_empty() {
                return Err("summary override file must be nonempty UTF-8".into());
            }
            Some(text)
        }
        None => None,
    };
    let summary_overridden = summary_override.is_some();
    let long_work = if mission_path.is_some() || rules_path.is_some() || ledger_path.is_some() {
        let mission = match &mission_path {
            Some(path) => String::from_utf8(playtime_local::read_private(
                path,
                playtime_protocol::long_work::MAX_MISSION_BYTES as u64,
            )?)?,
            None => String::new(),
        };
        let rules = match &rules_path {
            Some(path) => String::from_utf8(playtime_local::read_private(
                path,
                playtime_protocol::long_work::MAX_RULES_BYTES as u64,
            )?)?,
            None => String::new(),
        };
        let ledger = match &ledger_path {
            Some(path) => {
                let bytes = playtime_local::read_private(path, 256 * 1024)?;
                serde_json::from_slice::<playtime_protocol::long_work::Ledger>(&bytes)?
            }
            None => playtime_protocol::long_work::Ledger::default(),
        };
        let ctx = playtime_protocol::long_work::LongWorkContext {
            mission,
            rules,
            ledger,
        };
        ctx.validate()?;
        Some(ctx)
    } else {
        None
    };
    let scratch_dir = args.scratch_dir.map(|p| p.canonicalize()).transpose()?;
    let helper_seats_path = args.helper_seats.map(|p| p.canonicalize()).transpose()?;
    let helper_seats = helper_seats_path
        .as_ref()
        .map(|p| lead::HelperSeatsFile::load_private(p))
        .transpose()?;
    let mut protected = vec![run_dir.clone(), request, model_path.clone()];
    protected.extend(contract_path);
    protected.extend(mission_path);
    protected.extend(rules_path);
    protected.extend(ledger_path);
    protected.extend(summary_override_path);
    protected.extend(helper_seats_path);
    let external_pids = Arc::new(std::sync::Mutex::new(BTreeSet::<i32>::new()));
    let lock: ModelLock = serde_json::from_slice(&std::fs::read(&model_path)?)?;
    let limits = ProjectLimits {
        nano_cpus: 2_000_000_000,
        memory_bytes: 4 * 1024 * 1024 * 1024,
        tmp_bytes: 256 * 1024 * 1024,
        tmp_inodes: 32768,
        pids: 256,
        seed: 1042,
    };
    let mut native_workspace = None;
    let mut inplace_workspace = None;
    let mut docker_environment = None;
    let config = if args.tool_backend == ToolBackend::Native {
        let policy = args.native_policy.ok_or("missing native policy")?;
        let root = workspace.clone();
        let private = state.clone();
        let native = tokio::task::spawn_blocking(move || {
            native_project::Workspace::open(&policy, &root, &private, &protected)
        })
        .await??;
        let config = if let Some(contract) = &contract {
            readonly::config(&lock, &native, args.wall_seconds, args.role, contract)?
        } else {
            let config = worker::native_config(&lock, &native, args.wall_seconds)?;
            match &spec {
                Some(spec) => contract::configure(config, Some(native.policy()), spec)?,
                None => config,
            }
        };
        native_workspace = Some(native);
        config
    } else if in_place {
        let identity = args
            .environment_identity
            .clone()
            .ok_or("missing environment identity")?;
        let root = workspace.clone();
        let private = state.clone();
        let scratch_for_open = scratch_dir.clone();
        let external_pids_for_ws = external_pids.clone();
        let spill_for_ws = run_dir.join("tool-outputs");
        let tools = tokio::task::spawn_blocking(move || {
            if let Some(scratch) = scratch_for_open {
                inplace::Workspace::open_helper(&root, &scratch, &private, &protected, &identity)
            } else if read_only {
                inplace::Workspace::open_readonly(&root, &private, &protected, &identity)
                    .map(|ws| ws.with_spill_dir(spill_for_ws))
            } else {
                inplace::Workspace::open(&root, &private, &protected, &identity).map(|ws| {
                    ws.with_external_pids(external_pids_for_ws)
                        .with_spill_dir(spill_for_ws)
                })
            }
        })
        .await??;
        let config = if is_helper {
            helper::inplace_config(&lock, &tools, args.wall_seconds, &args.expected_claim_ids)?
        } else if is_lead {
            lead::inplace_config(
                &lock,
                &tools,
                helper_seats.as_ref().ok_or("missing helper seats")?,
                args.wall_seconds,
            )?
        } else if let Some(contract) = &contract {
            readonly::inplace_config(&lock, &tools, args.wall_seconds, args.role, contract)?
        } else {
            let config = worker::inplace_config(&lock, &tools, args.wall_seconds)?;
            match &spec {
                Some(spec) => contract::configure_in_place(config, tools.root(), spec)?,
                None => config,
            }
        };
        inplace_workspace = Some(tools);
        config
    } else {
        let image_path = image_path.ok_or("missing image lock")?;
        let mut protected = protected;
        protected.push(image_path.clone());
        let root = workspace.clone();
        let private = state.clone();
        let directory = Arc::new(
            tokio::task::spawn_blocking(move || {
                ProjectDirectory::open(&root, &private, &protected)
            })
            .await??,
        );
        let image_bytes = std::fs::read(&image_path)?;
        let image: Value = serde_json::from_slice(&image_bytes)?;
        let config = worker::config(&lock, &image, &directory, &limits, args.wall_seconds)?;
        docker_environment = Some((directory, image_bytes));
        match &spec {
            Some(spec) => contract::configure(config, None, spec)?,
            None => config,
        }
    };
    let generated_tokens = args.generated_tokens.unwrap_or(if read_only {
        readonly::DEFAULT_GENERATED_TOKENS
    } else {
        worker::DEFAULT_GENERATED_TOKENS
    });
    let config = worker::with_turn_limits(
        config,
        generated_tokens,
        args.tokens_per_call,
        args.model_seconds,
    )?;
    let config = if let Some(command_seconds) = args.command_seconds {
        worker::with_command_seconds(config, command_seconds)?
    } else {
        config
    };
    let has_long_work = long_work.is_some();
    let structured_summary = args.structured_summary || has_long_work;
    let config = if has_long_work
        || args.structured_summary
        || args.trigger_percent.is_some()
        || args.recent_exchanges.is_some()
    {
        worker::with_long_work(
            config,
            long_work,
            args.structured_summary,
            args.trigger_percent,
            args.recent_exchanges,
        )?
    } else {
        config
    };
    // A saved session resumes under the binding it was saved with, and only with
    // the limits this invocation sets (preserving saved `summary_tokens`, and
    // saved `command_seconds` unless explicitly overridden).
    let config = if resume {
        let overrides = playtime_chat::sessions::Overrides {
            summary_tokens: None,
            command_seconds: args
                .command_seconds
                .map(|_| config.execution.limits.command_seconds),
            ..playtime_chat::sessions::Overrides::all(&config)
        };
        playtime_chat::sessions::resume_config(
            &config,
            lock.earlier_fingerprint()?.as_ref(),
            &overrides,
            &session_path,
        )
    } else {
        config
    };
    // A new session's first turn would refuse this context only after the wrapper
    // has acquired the model. The same rule here refuses it before anything starts,
    // and says by how much. A resumed session keeps the context it began with.
    if !resume {
        config.check_headroom(&prompt)?;
    }
    let execution = native_workspace
        .as_ref()
        .map(native_project::Workspace::binding)
        .or(inplace_workspace.as_ref().map(inplace::Workspace::binding))
        .unwrap_or(json!({"capability":"project-docker-v1"}));
    let invocation = match (&contract, &spec) {
        (Some(contract), _) => Some(readonly::binding(
            args.role,
            contract,
            prompt.as_bytes(),
            args.repair_turns,
            args.caller_deadline_unix_ms,
            execution.clone(),
        )),
        (None, Some(spec)) => Some(contract::binding(
            spec,
            prompt.as_bytes(),
            args.repair_turns,
            args.caller_deadline_unix_ms,
            execution.clone(),
        )),
        (None, None) => None,
    };
    let prefix = match kind {
        Kind::Worker | Kind::Lead => "worker",
        Kind::Helper => "helper",
        Kind::Readonly | Kind::Contract => "invocation",
    };
    let bound = |mut value: Value| {
        if let Some(binding) = &invocation {
            value["invocation"] = binding.clone();
        }
        if is_lead {
            value["role"] = "lead".into();
        } else if is_helper {
            value["role"] = "helper".into();
        }
        value
    };
    if args.check_inputs {
        if resume {
            Session::try_open(&session_path, &config)?;
        }
        println!(
            "{}",
            bound(
                json!({"protocol":match kind {Kind::Readonly => "playtime-readonly", Kind::Contract => contract::PROTOCOL, Kind::Worker => "playtime-worker", Kind::Helper => "playtime-helper", Kind::Lead => "playtime-lead"},"version":worker::PROTOCOL,"inputs_valid":true,"execution":execution})
            )
        );
        return Ok(());
    }
    let inputs = contract
        .as_ref()
        .or(spec.as_ref().map(contract::Spec::contract))
        .map(|contract| (contract.bytes(), prompt.as_bytes()));
    let effective_wall_seconds = if matches!(kind, Kind::Worker | Kind::Lead) {
        caller_deadline.as_ref().map_or(args.wall_seconds, |d| {
            d.effective_wall_seconds(args.wall_seconds)
        })
    } else {
        args.wall_seconds
    };
    let wall_cap_seconds =
        (effective_wall_seconds < args.wall_seconds).then_some(effective_wall_seconds);
    let mut invoked_record = bound(
        json!({"schema_version":1,"session_id":session_id,"resume":resume,"configuration":config.fingerprint()?,"execution":execution}),
    );
    if let Some(capped) = wall_cap_seconds {
        invoked_record["effective_wall_seconds"] = capped.into();
    }
    let recorded = record_invocation(
        &records,
        &run_dir,
        kind,
        inputs,
        &invoked_record,
        bound(
            json!({"schema_version":1,"type":format!("{prefix}_started"),"session_id":session_id,"execution":execution}),
        ),
    )
    .await?;
    let log = recorded.log.clone();
    // Reach Docker before the model or a new session, so an outage leaves neither behind.
    let docker = match docker_environment {
        Some((directory, image_bytes)) => {
            let transport = Arc::new(Cli::resolve(
                std::path::Path::new("/usr/bin/docker"),
                std::path::Path::new("/var/run/docker.sock"),
                &state.join(format!("docker-{}", Token::generate()?.expose())),
            )?);
            let engine = docker::Engine::connect(
                transport,
                Instant::now() + Duration::from_secs(20),
                cancel.clone(),
            )
            .await?;
            let ready = engine
                .readiness(
                    &image_bytes,
                    Instant::now() + Duration::from_secs(20),
                    cancel.clone(),
                )
                .await?;
            Some((engine, ready, directory, image_bytes))
        }
        None => None,
    };
    let client = connect(
        &recorded,
        args.endpoint.as_deref(),
        args.allow_private_endpoint,
        lock,
        &cancel,
    )
    .await?;
    let saved_path = session_path.clone();
    let session = tokio::task::spawn_blocking(move || {
        if resume {
            Session::try_open(&saved_path, &config)
        } else {
            Session::create(&saved_path, config)
        }
    })
    .await??;
    if !resume {
        if let Some((_, _, _, image_bytes)) = &docker {
            playtime_chat::environment::save(&session_path, image_bytes)?;
        } else {
            let name = if inplace_workspace.is_some() {
                "inplace-execution.json"
            } else {
                "native-execution.json"
            };
            PrivateDirectory::open(&session_path, false)?
                .write_new(name, &serde_json::to_vec(&execution)?)?;
        }
    }
    let model = Arc::new(Mutex::new(Model {
        client,
        fenced: false,
    }));
    let mut docker_tools = None;
    let backend = if let Some(workspace) = native_workspace {
        worker::ProjectEffects::Native(Box::new(native_project::ProjectEffects {
            inner: playtime_chat::native::ModelEffects(model.clone()),
            workspace,
        }))
    } else if let Some(workspace) = inplace_workspace {
        worker::ProjectEffects::InPlace(Box::new(inplace::ProjectEffects {
            inner: playtime_chat::native::ModelEffects(model.clone()),
            workspace,
        }))
    } else {
        let (engine, ready, directory, _) = docker.ok_or("missing Docker environment")?;
        let tools = DockerTools {
            engine,
            ready,
            directory,
            limits,
            state,
            wall: args.wall_seconds,
            grant: if kind == Kind::Contract {
                "worker-contract"
            } else {
                "devbot-worker"
            },
        };
        let effects = tools.effects(model.clone()).await?;
        docker_tools = Some(tools);
        effects
    };
    let evidence_effects = worker::EvidenceEffects::new(backend, artifacts, 64 * 1024 * 1024)?;
    let evidence_effects = if read_only || is_helper {
        evidence_effects.with_all_tools()
    } else {
        evidence_effects
    };
    let effects: TaskEffects = Arc::new(Mutex::new(if let Some(seats) = helper_seats {
        TaskEffectsBackend::Lead(Box::new(lead::LeadEffects::new(
            evidence_effects,
            workspace.clone(),
            args.environment_identity
                .clone()
                .ok_or("missing environment identity")?,
            args.endpoint.clone().ok_or("missing endpoint")?,
            run_dir.clone(),
            seats,
            external_pids,
            effective_wall_seconds,
        )?))
    } else {
        TaskEffectsBackend::Standard(evidence_effects)
    }));
    let live_progress = matches!(
        kind,
        Kind::Worker | Kind::Lead | Kind::Helper | Kind::Readonly
    )
    .then(|| run_dir.join("live-progress.json"));
    let mut completed = turn(
        session,
        prompt,
        summary_override,
        wall_cap_seconds,
        effects.clone(),
        &log,
        &cancel,
        live_progress.clone(),
    )
    .await?;
    let mut total_timing = completed.timing.clone();
    let mut total_usage = completed.result.usage.clone();
    let mut rejected: Vec<Value> = Vec::new();
    // Contract and helper receipts always report repair turns. Read-only, worker,
    // and lead receipts report them only when the caller offered one, so other
    // invocations keep their exact bytes.
    let reported = kind == Kind::Contract
        || kind == Kind::Helper
        || (matches!(kind, Kind::Readonly | Kind::Worker | Kind::Lead) && args.repair_turns > 0);
    // The completed session keeps its lock until the terminal receipt is written.
    let (result, session) = loop {
        let cleanup = completed.result.cleanup;
        if completed.result.reason != playtime_core::StopReason::AgentFinished
            || cleanup != playtime_protocol::events::CleanupOutcome::Complete
        {
            if !matches!(kind, Kind::Readonly | Kind::Helper) {
                let _ = worker::save_long_work_artifacts(
                    &records,
                    &session_path,
                    Some(completed.result.run_id.as_str()),
                    None,
                    completed.long_work.as_ref(),
                    structured_summary,
                    summary_overridden,
                );
            }
            let failure = repairs(
                reported,
                &rejected,
                bound(
                    json!({"schema_version":1,"type":format!("{prefix}_failed"),"session_id":session_id,"reason":completed.result.reason,"cleanup":cleanup,"usage":total_usage,"timing":total_timing}),
                ),
            );
            if kind == Kind::Helper {
                records.write_new("helper-result.json", &serde_json::to_vec(&failure)?)?;
            } else if !matches!(kind, Kind::Worker | Kind::Lead) {
                records.write_new("invocation-result.json", &serde_json::to_vec(&failure)?)?;
            }
            emit(&log, failure).await?;
            return Err("worker turn did not finish; no automatic replay".into());
        }
        let session = completed
            .session
            .take()
            .ok_or("completed session unavailable")?;
        let (turn_id, response) = final_response(&session)?;
        let raw = match (kind, rejected.len()) {
            (Kind::Worker | Kind::Lead, 0) => "worker-report.raw.txt".to_owned(),
            (Kind::Worker | Kind::Lead, attempt) => {
                format!("worker-report.repair-{attempt}.raw.txt")
            }
            (Kind::Helper, 0) => "helper-report.raw.txt".to_owned(),
            (Kind::Helper, attempt) => format!("helper-report.repair-{attempt}.raw.txt"),
            (_, 0) => "response.raw.txt".to_owned(),
            (_, attempt) => format!("response.repair-{attempt}.raw.txt"),
        };
        let saved = match kind {
            Kind::Worker | Kind::Lead => match worker::save_report_with_raw(
                &response,
                &records,
                &raw,
                &artifact_directory,
                effects.lock().await.evidence(),
            )? {
                Ok((report, report_sha256)) => {
                    let mut receipt = repairs(
                        reported,
                        &rejected,
                        bound(
                            json!({"schema_version":1,"type":"worker_finished","session_id":session_id,"turn_id":turn_id,"cleanup":cleanup,"status":report.status,"usage":total_usage,"timing":total_timing,"report_sha256":report_sha256}),
                        ),
                    );
                    if kind == Kind::Lead
                        && let Ok(summary_bytes) =
                            records.read("helpers-summary.json", 4 * 1024 * 1024)
                    {
                        use sha2::Digest;
                        let sha: String = sha2::Sha256::digest(&summary_bytes)
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        receipt["helpers_summary_sha256"] = sha.into();
                    }
                    break (receipt, session);
                }
                Err(rejection) => {
                    if args.repair_turns == 0 {
                        let _ = worker::save_long_work_artifacts(
                            &records,
                            &session_path,
                            turn_id.as_str(),
                            session.checkpoint(),
                            session.long_work_state(),
                            structured_summary,
                            summary_overridden,
                        );
                        return Err(rejection.detail.into());
                    }
                    Err(rejection)
                }
            },
            Kind::Helper => {
                match helper::save_report(
                    &response,
                    &records,
                    &raw,
                    &artifact_directory,
                    effects.lock().await.evidence(),
                    scratch_dir.as_deref().ok_or("missing helper scratch_dir")?,
                    &args.expected_claim_ids,
                )? {
                    Ok((report, report_sha256)) => {
                        break (
                            repairs(
                                reported,
                                &rejected,
                                bound(json!({
                                    "schema_version": 1,
                                    "type": "helper_finished",
                                    "session_id": session_id,
                                    "turn_id": turn_id,
                                    "cleanup": cleanup,
                                    "status": report.status,
                                    "claims_count": report.claims.len(),
                                    "usage": total_usage,
                                    "timing": total_timing,
                                    "report_sha256": report_sha256
                                })),
                            ),
                            session,
                        );
                    }
                    Err(rejection) => Err(rejection),
                }
            }
            Kind::Readonly => readonly::save_response_for_role(
                args.role,
                &response,
                &records,
                &raw,
                contract.as_ref().ok_or("missing output contract")?,
            )?,
            Kind::Contract => contract::save_response(
                &response,
                &records,
                &raw,
                spec.as_ref().ok_or("missing output contract")?,
                &artifact_directory,
                effects.lock().await.evidence(),
            )?,
        };
        let rejection = match saved {
            Ok(response_sha256) => {
                break (
                    repairs(
                        reported,
                        &rejected,
                        bound(
                            json!({"schema_version":1,"type":"invocation_finished","session_id":session_id,"turn_id":turn_id,"cleanup":cleanup,"usage":total_usage,"timing":total_timing,"response_sha256":response_sha256}),
                        ),
                    ),
                    session,
                );
            }
            Err(rejection) => rejection,
        };
        // The rejected turn is complete, so stopping here leaves a contract session
        // resumable. A cancelled repair turn would fence it instead.
        let mut repair = (rejected.len() as u32) < args.repair_turns && !cancel.is_cancelled();
        // The caller stops the worker at its deadline, so a repair turn that
        // couldn't use its whole wall budget and clean up first never starts.
        let repair_needed = if matches!(kind, Kind::Worker | Kind::Lead | Kind::Readonly) {
            Duration::from_secs(args.wall_seconds.min(60))
        } else {
            Duration::from_secs(args.wall_seconds)
        };
        let late = repair
            && caller_deadline
                .as_ref()
                .is_some_and(|deadline| !deadline.allows(repair_needed));
        if late {
            eprintln!(
                "playtime-task: repair turn skipped: it could not finish and clean up before the caller deadline"
            );
            repair = false;
        }
        if repair && let Some(tools) = &docker_tools {
            match tools.effects(model.clone()).await {
                Ok(next) => effects.lock().await.set_project_effects(next),
                Err(error) => {
                    eprintln!("playtime-task: repair turn unavailable: {error}");
                    repair = false;
                }
            }
        }
        if !repair {
            if !matches!(kind, Kind::Readonly | Kind::Helper) {
                let _ = worker::save_long_work_artifacts(
                    &records,
                    &session_path,
                    turn_id.as_str(),
                    session.checkpoint(),
                    session.long_work_state(),
                    structured_summary,
                    summary_overridden,
                );
            }
            let fail_type = match kind {
                Kind::Helper => "helper_failed",
                Kind::Worker | Kind::Lead => "worker_failed",
                Kind::Readonly | Kind::Contract => "invocation_failed",
            };
            let mut failure = json!({"schema_version":1,"type":fail_type,"session_id":session_id,"turn_id":turn_id,"reason":rejection.reason,"cleanup":cleanup,"usage":total_usage,"timing":total_timing});
            // A read-only invocation offered no repair turn keeps its original receipt.
            if reported {
                failure["detail"] = rejection.detail.as_str().into();
            }
            let mut failure = repairs(reported, &rejected, bound(failure));
            if late {
                failure["repair_skipped"] = "caller_deadline".into();
            }
            if kind == Kind::Helper {
                records.write_new("helper-result.json", &serde_json::to_vec(&failure)?)?;
            } else if !matches!(kind, Kind::Worker | Kind::Lead) {
                records.write_new("invocation-result.json", &serde_json::to_vec(&failure)?)?;
            }
            emit(&log, failure).await?;
            return Err(rejection.into());
        }
        rejected.push(json!({"turn_id":turn_id,"reason":rejection.reason,"detail":rejection.detail,"cleanup":cleanup,"usage":completed.result.usage,"timing":completed.timing}));
        let correction = match kind {
            Kind::Readonly => readonly::repair_request(&rejection),
            Kind::Helper => helper::repair_request(&rejection),
            Kind::Worker | Kind::Lead => worker::repair_request(&rejection),
            Kind::Contract => contract::repair_request(&rejection),
        };
        let repair_wall_cap = match kind {
            Kind::Worker | Kind::Lead => caller_deadline.as_ref().and_then(|d| {
                let eff = d.effective_wall_seconds(args.wall_seconds);
                (eff < args.wall_seconds).then_some(eff)
            }),
            Kind::Readonly => {
                // Read-only repair turns only re-emit or fix the rejected JSON;
                // cap them at 3 minutes so a formatting slip cannot burn another full exploration pass.
                let cap = args.wall_seconds.min(180);
                let cap = caller_deadline
                    .as_ref()
                    .map_or(cap, |d| d.effective_wall_seconds(cap));
                (cap < args.wall_seconds).then_some(cap)
            }
            Kind::Contract | Kind::Helper => None,
        };
        completed = turn(
            session,
            correction,
            None,
            repair_wall_cap,
            effects.clone(),
            &log,
            &cancel,
            live_progress.clone(),
        )
        .await?;
        total_usage.known_generated_tokens = total_usage
            .known_generated_tokens
            .saturating_add(completed.result.usage.known_generated_tokens);
        total_usage.unknown_reserved_tokens = total_usage
            .unknown_reserved_tokens
            .saturating_add(completed.result.usage.unknown_reserved_tokens);
        total_usage.unknown_requests = total_usage
            .unknown_requests
            .saturating_add(completed.result.usage.unknown_requests);
        total_usage.budget_charged_tokens = total_usage
            .budget_charged_tokens
            .saturating_add(completed.result.usage.budget_charged_tokens);
        total_usage.usage_complete =
            total_usage.usage_complete && completed.result.usage.usage_complete;
        total_timing.merge(&completed.timing, total_usage.known_generated_tokens);
    };
    if let Some(turn_id) = result.get("turn_id").and_then(Value::as_str) {
        worker::save_long_work_artifacts(
            &records,
            &session_path,
            Some(turn_id),
            session.checkpoint(),
            session.long_work_state(),
            structured_summary,
            summary_overridden,
        )?;
    }
    records.write_new(
        &format!("{prefix}-result.json"),
        &serde_json::to_vec(&result)?,
    )?;
    emit(&log, result).await?;
    log.lock()
        .map_err(|_| "worker event writer failed")?
        .file
        .sync_all()?;
    Ok(())
}

#[tokio::main]
async fn main() {
    let cancel = CancellationToken::new();
    let signals = cancel.clone();
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
    let mut hangup =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).expect("SIGHUP");
    tokio::spawn(async move {
        tokio::select! {_=tokio::signal::ctrl_c()=>(),_=terminate.recv()=>(),_=hangup.recv()=>()};
        signals.cancel();
    });
    if let Err(error) = run(Args::parse(), cancel.clone()).await {
        eprintln!("playtime-task: {error}");
        std::process::exit(if cancel.is_cancelled() { 130 } else { 1 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invocation_records_exist_before_a_client_can_be_built() {
        let root = std::env::temp_dir().join(format!(
            "playtime-task-records-{}",
            Token::generate().unwrap().expose()
        ));
        let records = PrivateDirectory::open(&root, true).unwrap();
        let recorded = record_invocation(
            &records,
            &root,
            Kind::Readonly,
            Some(("{}".as_bytes(), "Assignment".as_bytes())),
            &json!({"schema_version":1}),
            json!({"type":"invocation_started"}),
        )
        .await
        .unwrap();
        // A caller may treat the absence of all four as proof that an attempt
        // never reached the model, since `connect` needs what this returned.
        for name in [
            "output-contract.json",
            "request.txt",
            "invocation.json",
            "invocation-events.jsonl",
        ] {
            assert!(root.join(name).is_file(), "{name}");
        }
        assert_eq!(records.read("request.txt", 64).unwrap(), b"Assignment");
        assert_eq!(
            std::fs::read_to_string(root.join("invocation-events.jsonl")).unwrap(),
            "{\"type\":\"invocation_started\"}\n"
        );
        drop(recorded);
        std::fs::remove_dir_all(root).unwrap();
    }
}
