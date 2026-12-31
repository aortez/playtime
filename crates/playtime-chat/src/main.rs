use clap::{Parser, ValueEnum};
mod oneshot;
use playtime_chat::{
    Result,
    native::{Journal, Model, ModelEffects, NativeEffects},
    output::{Output, clean},
    prompt::AgentPrompt,
    runtime::{self, Effects},
    sessions::Overrides,
    terminal::{Console, Key},
};
use playtime_core::{CommonLimits, RunMode, Sha256Digest, WorkshopLimits};
use playtime_docker::{
    self as docker,
    project::{ProjectDirectory, ProjectLimits, ProjectWorkspace},
    transport::Cli,
};
use playtime_engine::{
    ToolPolicy,
    chat::ConversationConfig,
    compaction::CompactionSettings,
    execution::{ExecutionConfig, ToolProfile},
};
use playtime_harness::Session;
use playtime_local::{PrivateDirectory, Token};
use playtime_strata::{Client, Endpoint, ModelLock};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    io::{self, IsTerminal},
    num::NonZeroU64,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Writes one diagnostic line and ignores a failed terminal. `eprintln!` panics on
/// EIO, and a hangup during a turn must not skip its records or owned cleanup.
macro_rules! note {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

// A new session's limits. A reopened session keeps the limits it was saved with,
// apart from those given explicitly.
const WALL_SECONDS: u64 = 1800;
const MODEL_SECONDS: u64 = 600;
const TOKENS_PER_CALL: u64 = 16384;
const GENERATED_TOKENS: u64 = 65536;
const SUMMARY_TOKENS: u64 = 16384;

/// Default compaction summary allowance scaled safely to the locked context
/// and per-call output cap: 16k on 128K+ context models, 8k on 64K+, 4k below.
fn default_summary_tokens(context_tokens: u64, tokens_per_call: u64) -> u64 {
    let desired = if context_tokens >= 131_072 {
        SUMMARY_TOKENS
    } else if context_tokens >= 65_536 {
        8192
    } else {
        4096
    };
    desired.min(tokens_per_call)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, ValueEnum)]
enum Preset {
    #[default]
    Workshop,
    CodingHost,
    Mouse,
    Spacewars,
    Pmttm,
    Devbot,
}

#[derive(Parser)]
#[command(
    about = "Project chat using Playtime's compacting harness and a caller-owned Strata endpoint",
    group(clap::ArgGroup::new("one_shot").args(["prompt", "prompt_file"])),
    version
)]
struct Args {
    /// Loopback endpoint held through the host's exclusive session helper.
    #[arg(long, required_unless_present_any = ["select_session", "list_sessions", "inspect_interrupted"])]
    endpoint: Option<String>,
    /// Reviewed identity lock. The server owner must verify its host artifacts.
    #[arg(long)]
    model_lock: PathBuf,
    #[arg(long)]
    image_lock: Option<PathBuf>,
    /// workshop uses Docker; coding-host uses host tools; mouse runs Mouse rover tools; spacewars runs Space Wars CLI + training tools; pmttm runs Prusa CORE One+ tools; devbot runs read+preview Devbot operator advisor tools.
    #[arg(long, value_enum, default_value_t = Preset::Workshop)]
    preset: Preset,
    /// Loopback Devbot service HTTP URL (http://127.0.0.1:<port>), for --preset devbot.
    #[arg(long, conflicts_with = "devbot_sim")]
    devbot_url: Option<String>,
    /// Private 0600 file holding the scoped read+preview-only Devbot chat bearer token (--preset devbot).
    #[arg(long, requires = "devbot_url")]
    devbot_token_file: Option<PathBuf>,
    /// Current Devbot service instance identifier (--preset devbot).
    #[arg(long, requires = "devbot_url")]
    devbot_instance: Option<String>,
    /// Devbot project UUID scoped to this operator chat (--preset devbot).
    #[arg(long)]
    devbot_project: Option<String>,
    /// Use the deterministic simulated Devbot backend instead of a live service (--preset devbot).
    #[arg(long)]
    devbot_sim: bool,
    /// Live Mouse rover HTTP URL (e.g. http://mouse.local:7421), for --preset mouse.
    #[arg(long, conflicts_with = "mouse_sim")]
    mouse_url: Option<String>,
    /// Use the deterministic simulated Mouse rover instead of live hardware (--preset mouse).
    #[arg(long)]
    mouse_sim: bool,
    /// Start the simulated Mouse rover unplugged/discharging instead of charging (--mouse-sim).
    #[arg(long, requires = "mouse_sim")]
    mouse_sim_unplugged: bool,
    /// Use a fixed forward camera in the simulated Mouse room.
    #[arg(long, requires = "mouse_sim")]
    mouse_sim_fixed_camera: bool,
    /// Explicitly arm bounded wheel steps and paths for --preset mouse (still refused while charging).
    #[arg(long)]
    allow_motion: bool,
    /// Overhead arena camera source for --preset mouse: `auto` (default for live), `off`,
    /// loopback bridge URL (`http://127.0.0.1:<port>`), or path to a `mouse-arena` helper binary.
    #[arg(long)]
    arena_cam: Option<String>,
    /// Local pmttmd HTTP URL (e.g. http://127.0.0.1:7431), for --preset pmttm.
    #[arg(long)]
    pmttm_url: Option<String>,
    /// Explicitly arm print start/pause/resume/stop controls for --preset pmttm.
    #[arg(long)]
    allow_print: bool,
    /// Persistent Markdown notes path for --preset mouse, --preset spacewars, or --preset pmttm.
    #[arg(long)]
    notes_file: Option<PathBuf>,
    /// Durable cross-session JSON memory file for --preset mouse (read-only by tools; changes are confirm-gated).
    #[arg(long)]
    memory_file: Option<PathBuf>,
    /// Live Space Wars Unix control socket for --preset spacewars (default: /tmp/spacewars-control.sock).
    #[arg(long, conflicts_with = "spacewars_sim")]
    spacewars_socket: Option<PathBuf>,
    /// Remote Space Wars trainer address for --preset spacewars (e.g. framework.local:7878).
    #[arg(long, conflicts_with = "spacewars_sim")]
    training_remote: Option<String>,
    /// Use the deterministic simulated Space Wars app + trainer (--preset spacewars).
    #[arg(long)]
    spacewars_sim: bool,
    /// Path override for `spacewars-cli` (--preset spacewars).
    #[arg(long)]
    spacewars_cli: Option<PathBuf>,
    /// Path override for `engine-agent` (--preset spacewars).
    #[arg(long)]
    engine_agent: Option<PathBuf>,
    /// Path override for `engine-client` (--preset spacewars, used by spacewars_film_play and spacewars_stage_session).
    #[arg(long)]
    engine_client: Option<PathBuf>,
    /// Output directory for rendered stage-play MP4s (--preset spacewars; overrides SPACEWARS_FILM_DIR).
    #[arg(long, conflicts_with = "spacewars_sim")]
    spacewars_film_dir: Option<PathBuf>,
    /// Allow live Space Wars app/UI/Clock/input mutations without confirmation (--preset spacewars; default off).
    #[arg(long)]
    allow_app_control: bool,
    /// Allow training queue mutations without confirmation (--preset spacewars; default off).
    #[arg(long)]
    allow_training_mutations: bool,
    /// Enable the per-session sandboxed Python 3 scratchpad (`scratch_run`, `scratch_files`).
    /// Enabled automatically for `--preset mouse` unless `--no-scratchpad` is passed.
    #[arg(long, conflicts_with = "no_scratchpad")]
    scratchpad: bool,
    /// Disable the per-session sandboxed Python 3 scratchpad (for `--preset mouse`).
    #[arg(long)]
    no_scratchpad: bool,
    /// Explicit per-session scratchpad root directory (default: `<notes_dir>/scratchpad` or `<session>/scratchpad`).
    #[arg(long)]
    scratch_dir: Option<PathBuf>,
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    /// Private state outside the workspace (default: ~/.local/state/playtime-chat).
    #[arg(long)]
    state_dir: Option<PathBuf>,
    /// Create or reopen this private session directory. Only completed turns resume.
    #[arg(long)]
    session: Option<PathBuf>,
    /// Pick a compatible saved conversation locally, without starting inference.
    #[arg(long, conflicts_with_all = ["session", "recover_compaction", "recover_interrupted", "inspect_interrupted", "prompt", "list_sessions", "endpoint"])]
    select_session: bool,
    /// List recent compatible sessions as JSON without contacting inference.
    #[arg(long, conflicts_with_all = ["session", "recover_compaction", "recover_interrupted", "inspect_interrupted", "prompt", "endpoint"])]
    list_sessions: bool,
    /// Fork the last completed history after a truncated first compaction.
    /// Raises the summary cap to --summary-tokens (default: 4096); keeps the
    /// failed session and all evidence intact.
    #[arg(long, conflicts_with = "session")]
    recover_compaction: Option<PathBuf>,
    /// Inspect a stopped turn locally; does not start inference or execute tools.
    #[arg(long, conflicts_with_all = ["session", "recover_compaction", "recover_interrupted", "prompt", "endpoint"])]
    inspect_interrupted: Option<PathBuf>,
    /// Fork completed history and an interruption report; never replay tools.
    #[arg(long, conflicts_with = "recover_compaction")]
    recover_interrupted: Option<PathBuf>,
    /// Accept that tools without results may have partially changed project files.
    #[arg(long, requires = "recover_interrupted")]
    acknowledge_uncertain_tools: bool,
    /// Run one turn and exit; otherwise open basic interactive chat.
    #[arg(long)]
    prompt: Option<String>,
    /// Read one exact UTF-8 prompt from a regular file and start a fresh session.
    #[arg(long, conflicts_with_all = ["prompt", "session", "recover_compaction", "recover_interrupted", "select_session", "list_sessions", "inspect_interrupted"])]
    prompt_file: Option<PathBuf>,
    /// Retain host-tool cleanup evidence for a one-shot launcher invocation.
    #[arg(long, requires_all = ["prompt_file", "launch_id"])]
    completion_receipt: Option<PathBuf>,
    #[arg(long, requires = "completion_receipt")]
    launch_id: Option<String>,
    /// Coding instructions; a saved conversation reopens only with the prompt it was created with.
    #[arg(long, value_enum, default_value_t)]
    agent_prompt: AgentPrompt,
    #[arg(long, requires = "one_shot")]
    json: bool,
    /// Print model text as it arrives instead of showing a compact activity row.
    #[arg(long)]
    stream: bool,
    /// Context tokens (default: the locked server context, or a saved session's own).
    #[arg(long)]
    context_tokens: Option<u64>,
    /// Seconds per turn (default: 1800, or a saved session's own).
    #[arg(long)]
    wall_seconds: Option<u64>,
    /// Output tokens per model call (default: 16384, or a saved session's own).
    #[arg(long)]
    tokens_per_call: Option<u64>,
    /// Generated tokens per turn (default: 65536, or a saved session's own).
    #[arg(long)]
    generated_tokens: Option<u64>,
    /// Output tokens per compaction summary (default: 16384 on 128K+ context, else 8192/4096; or a saved session's own).
    #[arg(long)]
    summary_tokens: Option<u64>,
    #[arg(long, default_value_t = 16384)]
    output_bytes: u32,
}
fn scratchpad_enabled(args: &Args) -> bool {
    if args.no_scratchpad {
        false
    } else {
        args.scratchpad || args.preset == Preset::Mouse
    }
}

fn config(
    args: &Args,
    lock: &ModelLock,
    binding: &serde_json::Value,
    inventory: String,
    limits: Option<&ProjectLimits>,
) -> Result<ConversationConfig> {
    let context = args.context_tokens.unwrap_or(lock.identity.context_tokens);
    if context > lock.identity.context_tokens {
        return Err("requested context exceeds the locked server context".into());
    }
    let workspace = Sha256Digest::new(
        Sha256::digest(serde_json::to_vec(binding)?)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )?;
    let use_scratchpad = scratchpad_enabled(args);
    let config = ConversationConfig {
        schema_version: if matches!(
            args.preset,
            Preset::CodingHost | Preset::Mouse | Preset::Spacewars | Preset::Pmttm | Preset::Devbot
        ) || use_scratchpad
        {
            2
        } else {
            1
        },
        model: lock.fingerprint()?,
        workspace,
        instructions: match args.preset {
            Preset::CodingHost => args.agent_prompt.host_instructions(),
            Preset::Mouse => args.agent_prompt.mouse_instructions(),
            Preset::Spacewars => args.agent_prompt.spacewars_instructions(),
            Preset::Pmttm => args.agent_prompt.pmttm_instructions(),
            Preset::Devbot => args.agent_prompt.devbot_instructions(),
            Preset::Workshop => args.agent_prompt.instructions(),
        },
        inventory,
        mode: if (args.preset == Preset::Mouse && args.mouse_sim)
            || (args.preset == Preset::Spacewars && args.spacewars_sim)
            || (args.preset == Preset::Devbot && args.devbot_sim)
        {
            RunMode::Simulation
        } else {
            RunMode::LiveSmoke
        },
        execution: ExecutionConfig {
            tool_profile: match args.preset {
                Preset::CodingHost => ToolProfile::HostV1,
                Preset::Mouse => ToolProfile::MouseV1,
                Preset::Spacewars => ToolProfile::SpacewarsV1,
                Preset::Pmttm => ToolProfile::PmttmV1,
                Preset::Devbot => ToolProfile::DevbotV1,
                Preset::Workshop => ToolProfile::Workshop,
            },
            tool_policy: if (args.preset == Preset::Mouse && args.mouse_sim)
                || (args.preset == Preset::Spacewars && args.spacewars_sim)
                || (args.preset == Preset::Devbot && args.devbot_sim)
            {
                ToolPolicy::Simulation
            } else {
                ToolPolicy::ConfirmedExternal {
                    return_overhead_ms: 1000,
                }
            },
            sampling_seed: limits.map_or(1042, |limits| limits.seed),
            limits: CommonLimits {
                wall_seconds: args.wall_seconds.unwrap_or(WALL_SECONDS).try_into()?,
                generated_tokens: args
                    .generated_tokens
                    .unwrap_or(GENERATED_TOKENS)
                    .try_into()?,
                tokens_per_call: args.tokens_per_call.unwrap_or(TOKENS_PER_CALL).try_into()?,
                context_tokens: context.try_into()?,
                model_seconds: MODEL_SECONDS.try_into()?,
                command_seconds: (match args.preset {
                    Preset::CodingHost => 300,
                    Preset::Mouse => 120,
                    Preset::Spacewars => 180,
                    Preset::Pmttm => 120,
                    Preset::Devbot => 150,
                    Preset::Workshop => 90,
                })
                .try_into()?,
                output_bytes: u64::from(args.output_bytes).try_into()?,
                log_bytes: (16 * 1024 * 1024).try_into()?,
            },
            workshop: limits
                .map(|limits| -> Result<WorkshopLimits> {
                    Ok(WorkshopLimits {
                        cpu_cores: 2.0,
                        memory_bytes: limits.memory_bytes.try_into()?,
                        workspace_bytes: (1024 * 1024).try_into()?,
                        tmp_bytes: limits.tmp_bytes.try_into()?,
                        pids: limits.pids.try_into()?,
                    })
                })
                .transpose()?,
            scratchpad: use_scratchpad,
        },
        compaction: CompactionSettings {
            allow_finish_run: false,
            summary_tokens: args
                .summary_tokens
                .unwrap_or_else(|| {
                    default_summary_tokens(context, args.tokens_per_call.unwrap_or(TOKENS_PER_CALL))
                })
                .try_into()?,
            ..Default::default()
        },
    };
    Ok(config)
}
/// The limits given explicitly, which a reopened session takes instead of its own.
fn explicit_limits(args: &Args) -> Result<Overrides> {
    let explicit = |value: Option<u64>| value.map(NonZeroU64::try_from).transpose();
    Ok(Overrides {
        wall_seconds: explicit(args.wall_seconds)?,
        generated_tokens: explicit(args.generated_tokens)?,
        tokens_per_call: explicit(args.tokens_per_call)?,
        context_tokens: explicit(args.context_tokens)?,
        // No flag sets it, so a saved session keeps its own.
        model_seconds: None,
        command_seconds: None,
        // Compaction recovery exists to raise the summary cap, so the new cap
        // never comes from the source session.
        summary_tokens: if args.recover_compaction.is_some() {
            Some(args.summary_tokens.unwrap_or(SUMMARY_TOKENS).try_into()?)
        } else {
            explicit(args.summary_tokens)?
        },
    })
}
async fn read_prompt<W: io::Write, D: io::Write>(
    input: &mut Console,
    shutdown: &CancellationToken,
    output: &mut Output<W, D>,
) -> Result<Option<String>> {
    loop {
        let Some(line) = input.prompt(shutdown).await? else {
            return Ok(None);
        };
        match line.trim() {
            "/quit" | "/exit" => return Ok(None),
            "/help" => {
                println!(
                    "Paste inserts an editable multiline message; Enter submits it. Escape, Ctrl-C or /stop cancels a running turn. /tool lists recent results; /tool N shows captured output. /quit exits. Safely stopped turns return to input with completed history and a recovery notice. Unknown tool outcomes require explicit recovery. /paste then /end also accepts multiple lines."
                );
            }
            line if line == "/tool" || line.starts_with("/tool ") => {
                let number = line[5..].trim();
                if number.is_empty() {
                    output.inspect_tool(None)?;
                } else if let Ok(number) = number.parse::<usize>() {
                    output.inspect_tool(Some(number))?;
                } else {
                    println!("Use /tool to list results or /tool N to inspect one.");
                }
            }
            "/paste" => {
                println!("Paste text; finish with /end on a line by itself.");
                let mut text = String::new();
                loop {
                    let Some(line) = input.prompt(shutdown).await? else {
                        return Ok(None);
                    };
                    if line == "/end" {
                        break;
                    }
                    text.push_str(&line);
                    text.push('\n');
                    if text.len() > playtime_engine::chat::MAX_USER_BYTES {
                        return Err("paste exceeds 256 KiB".into());
                    }
                }
                if !text.trim().is_empty() {
                    return Ok(Some(text));
                }
            }
            "" => (),
            _ => return Ok(Some(line)),
        }
    }
}
async fn recover_stopped_turn(
    input: &mut Console,
    shutdown: &CancellationToken,
    source: &std::path::Path,
    destination: &std::path::Path,
    config: &ConversationConfig,
) -> Result<Session> {
    let path = source.to_owned();
    let c = config.clone();
    let report =
        tokio::task::spawn_blocking(move || Session::inspect_interrupted(&path, &c)).await??;
    let acknowledge = report.uncertain_tools != 0;
    if acknowledge {
        note!("{}", clean(&report.context()?));
        loop {
            note!(
                "Turn stopped and processes cleaned up, but some tool outcomes were not recorded. Inspect possible partial changes. Type /recover to acknowledge and continue, or /quit to exit. Nothing will be replayed."
            );
            match input.prompt(shutdown).await?.as_deref().map(str::trim) {
                Some("/recover") => break,
                None | Some("/quit" | "/exit") => {
                    return Err("stopped turn retained; recovery not acknowledged".into());
                }
                _ => (),
            }
        }
    }
    let source = source.to_owned();
    let destination = destination.to_owned();
    let config = config.clone();
    Ok(tokio::task::spawn_blocking(move || {
        Session::recover_interrupted(&source, &destination, config, acknowledge)
    })
    .await??)
}

async fn main_run(mut args: Args) -> Result<i32> {
    if let Some(path) = &args.prompt_file {
        args.prompt = Some(oneshot::prompt(path)?);
    }
    if args.completion_receipt.is_some() && args.preset != Preset::CodingHost {
        return Err("completion receipts currently require --preset coding-host".into());
    }
    if let Some(path) = &args.completion_receipt {
        oneshot::check_slot(path)?;
    }
    if args.preset == Preset::CodingHost
        && (args.image_lock.is_some() || matches!(args.agent_prompt, AgentPrompt::Minimal))
    {
        return Err("coding-host uses host tools and a full coding prompt; image locks and the legacy minimal prompt do not apply".into());
    }
    if args.preset == Preset::Mouse {
        if args.image_lock.is_some() {
            return Err("mouse preset does not use a Docker image lock".into());
        }
        if args.mouse_url.is_none() && !args.mouse_sim {
            return Err(
                "--preset mouse requires either --mouse-url <http://host:7421> or --mouse-sim"
                    .into(),
            );
        }
    } else if args.mouse_url.is_some()
        || args.mouse_sim
        || args.allow_motion
        || args.arena_cam.is_some()
        || args.memory_file.is_some()
    {
        return Err("mouse flags require --preset mouse".into());
    }
    if args.preset == Preset::Spacewars {
        if args.image_lock.is_some() {
            return Err("spacewars preset does not use a Docker image lock".into());
        }
    } else if args.spacewars_socket.is_some()
        || args.training_remote.is_some()
        || args.spacewars_sim
        || args.spacewars_cli.is_some()
        || args.engine_agent.is_some()
        || args.engine_client.is_some()
        || args.spacewars_film_dir.is_some()
        || args.allow_app_control
        || args.allow_training_mutations
    {
        return Err("spacewars flags require --preset spacewars".into());
    }
    if args.preset == Preset::Pmttm {
        if args.image_lock.is_some() {
            return Err("pmttm preset does not use a Docker image lock".into());
        }
    } else if args.pmttm_url.is_some() || args.allow_print {
        return Err("pmttm flags require --preset pmttm".into());
    }
    if args.notes_file.is_some()
        && !matches!(
            args.preset,
            Preset::Mouse | Preset::Spacewars | Preset::Pmttm
        )
    {
        return Err(
            "--notes-file requires --preset mouse, --preset spacewars, or --preset pmttm".into(),
        );
    }
    if args.preset == Preset::Devbot {
        if args.image_lock.is_some() {
            return Err("devbot preset does not use a Docker image lock".into());
        }
        if args.devbot_project.is_none() {
            return Err("--preset devbot requires --devbot-project <UUID>".into());
        }
        if args.devbot_sim {
            if args.devbot_url.is_some()
                || args.devbot_token_file.is_some()
                || args.devbot_instance.is_some()
            {
                return Err("--devbot-sim cannot be combined with live devbot flags".into());
            }
        } else if args.devbot_url.is_none()
            || args.devbot_token_file.is_none()
            || args.devbot_instance.is_none()
        {
            return Err(
                "--preset devbot requires either --devbot-sim or all of --devbot-url, --devbot-token-file, and --devbot-instance"
                    .into(),
            );
        }
    } else if args.devbot_url.is_some()
        || args.devbot_token_file.is_some()
        || args.devbot_instance.is_some()
        || args.devbot_project.is_some()
        || args.devbot_sim
    {
        return Err("devbot flags require --preset devbot".into());
    }
    let image_path = args.image_lock.clone().unwrap_or_else(|| {
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../environments/general.lock.json"
        ))
    });
    let shutdown = CancellationToken::new();
    if !(args.select_session || args.list_sessions || args.inspect_interrupted.is_some()) {
        let signal_cancel = shutdown.clone();
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        tokio::spawn(async move {
            tokio::select! {_=terminate.recv()=>(),_=hangup.recv()=>()};
            signal_cancel.cancel();
        });
    }
    let private = args.state_dir.clone().unwrap_or(
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or("HOME is not set; pass --state-dir")?
            .join(".local/state/playtime-chat"),
    );
    PrivateDirectory::open(&private, true)?;
    let private = std::fs::canonicalize(private)?;
    let session_path = args
        .session
        .clone()
        .unwrap_or(private.join(format!("session-{}", Token::generate()?.expose())));
    let local_selection =
        args.select_session || args.list_sessions || args.inspect_interrupted.is_some();
    let mut session_path = if local_selection {
        session_path
    } else {
        PrivateDirectory::open(&session_path, true)?;
        std::fs::canonicalize(session_path)?
    };
    let project = args.workspace.clone();
    let state = private.clone();
    let mut protected = vec![args.model_lock.clone(), image_path.clone()];
    if !local_selection {
        protected.push(session_path.clone());
    }
    for source in [
        &args.recover_compaction,
        &args.recover_interrupted,
        &args.inspect_interrupted,
    ]
    .into_iter()
    .flatten()
    {
        protected.push(source.clone());
    }
    let mut directory = None;
    let mut host = None;
    let mut mouse = None;
    let mut spacewars = None;
    let mut pmttm = None;
    let mut devbot = None;
    let mut standalone_scratchpad = None;
    let use_scratchpad = scratchpad_enabled(&args);
    let root;
    if args.preset == Preset::CodingHost {
        let output_bytes = args.output_bytes;
        let workspace = tokio::task::spawn_blocking(move || {
            playtime_chat::host::Workspace::open(&project, &state, output_bytes)
        })
        .await??;
        root = workspace.root.clone();
        host = Some(Arc::new(Mutex::new(workspace)));
    } else if args.preset == Preset::Mouse {
        let notes_path = args
            .notes_file
            .clone()
            .unwrap_or_else(|| session_path.join("mouse-notes.md"));
        let target = if let Some(base_url) = args.mouse_url.clone() {
            playtime_chat::mouse::MouseTarget::Live { base_url }
        } else {
            playtime_chat::mouse::MouseTarget::Simulated(playtime_chat::mouse::SimMouseConfig {
                fixed_camera: args.mouse_sim_fixed_camera,
                charging: !args.mouse_sim_unplugged,
                tether_state: if args.mouse_sim_unplugged {
                    "disconnected".into()
                } else {
                    "connected".into()
                },
                ..Default::default()
            })
        };
        let arena_cam = match args.arena_cam.as_deref() {
            Some(spec) => Some(playtime_chat::mouse::ArenaCameraSource::parse(spec)?),
            None => None,
        };
        let mut workspace = playtime_chat::mouse::MouseWorkspace::open(
            target,
            args.allow_motion,
            notes_path.clone(),
        )?
        .with_memory_file(args.memory_file.clone());
        if let Some(src) = arena_cam {
            workspace = workspace.with_arena_camera(src)?;
        }
        if use_scratchpad {
            if local_selection {
                workspace = workspace.with_scratchpad_enabled(true);
            } else {
                let scratch_root = args.scratch_dir.clone().unwrap_or_else(|| {
                    notes_path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(&session_path)
                        .join("scratchpad")
                });
                let preview_dir = notes_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.join("tool-images"));
                let scratch = playtime_chat::scratchpad::Scratchpad::open(
                    playtime_chat::scratchpad::ScratchpadConfig::new(scratch_root, preview_dir),
                )?;
                workspace = workspace.with_scratchpad(Some(scratch));
            }
        }
        root = PathBuf::from(workspace.target_label());
        mouse = Some(Arc::new(Mutex::new(workspace)));
    } else if args.preset == Preset::Spacewars {
        let notes_path = args
            .notes_file
            .clone()
            .unwrap_or_else(|| session_path.join("spacewars-notes.md"));
        let target = if args.spacewars_sim {
            playtime_chat::spacewars::SpacewarsTarget::Simulated
        } else {
            playtime_chat::spacewars::SpacewarsTarget::live(
                args.spacewars_socket.clone(),
                args.training_remote.clone(),
                args.spacewars_cli.clone(),
                args.engine_agent.clone(),
                args.engine_client.clone(),
                args.spacewars_film_dir.clone(),
            )
        };
        let workspace = playtime_chat::spacewars::SpacewarsWorkspace::open(
            target,
            args.allow_app_control,
            args.allow_training_mutations,
            notes_path,
        )?;
        root = PathBuf::from(workspace.target_label());
        spacewars = Some(Arc::new(Mutex::new(workspace)));
    } else if args.preset == Preset::Pmttm {
        let notes_path = args
            .notes_file
            .clone()
            .unwrap_or_else(|| session_path.join("pmttm-notes.md"));
        let base_url = args
            .pmttm_url
            .clone()
            .unwrap_or_else(|| "http://127.0.0.1:7431".into());
        let workspace =
            playtime_chat::pmttm::PmttmWorkspace::open(base_url, args.allow_print, notes_path)?;
        root = PathBuf::from(workspace.target_label());
        pmttm = Some(Arc::new(Mutex::new(workspace)));
    } else if args.preset == Preset::Devbot {
        let project_id = args
            .devbot_project
            .clone()
            .ok_or("missing --devbot-project")?;
        let target = if args.devbot_sim {
            playtime_chat::devbot::DevbotTarget::Simulated {
                project: project_id,
            }
        } else {
            playtime_chat::devbot::DevbotTarget::Live {
                base_url: args.devbot_url.clone().ok_or("missing --devbot-url")?,
                instance: args
                    .devbot_instance
                    .clone()
                    .ok_or("missing --devbot-instance")?,
                project: project_id,
                token_file: args
                    .devbot_token_file
                    .clone()
                    .ok_or("missing --devbot-token-file")?,
            }
        };
        let workspace =
            playtime_chat::devbot::DevbotWorkspace::open(target, args.output_bytes as usize)?;
        root = PathBuf::from(workspace.target_label());
        devbot = Some(Arc::new(Mutex::new(workspace)));
    } else {
        let opened = tokio::task::spawn_blocking(move || {
            ProjectDirectory::open(&project, &state, &protected)
        })
        .await??;
        root = opened.root().path().to_owned();
        directory = Some(Arc::new(opened));
    }
    if use_scratchpad && args.preset != Preset::Mouse && !local_selection {
        let scratch_root = args
            .scratch_dir
            .clone()
            .unwrap_or_else(|| session_path.join("scratchpad"));
        let preview_dir = Some(
            scratch_root
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(&session_path)
                .join("tool-images"),
        );
        let scratch = playtime_chat::scratchpad::Scratchpad::open(
            playtime_chat::scratchpad::ScratchpadConfig::new(scratch_root, preview_dir),
        )?;
        standalone_scratchpad = Some(Arc::new(Mutex::new(scratch)));
    }
    let lock: ModelLock = serde_json::from_slice(&std::fs::read(&args.model_lock)?)?;
    let uses_docker = args.preset == Preset::Workshop;
    let image_bytes = if uses_docker {
        std::fs::read(&image_path)?
    } else {
        Vec::new()
    };
    if image_bytes.len() > 65536 {
        return Err("image lock exceeds 64 KiB".into());
    }
    let image: serde_json::Value = if uses_docker {
        serde_json::from_slice(&image_bytes)?
    } else {
        serde_json::Value::Null
    };
    let limits = uses_docker.then_some(ProjectLimits {
        nano_cpus: 2_000_000_000,
        memory_bytes: 4 * 1024 * 1024 * 1024,
        tmp_bytes: 256 * 1024 * 1024,
        tmp_inodes: 32768,
        pids: 256,
        seed: 1042,
    });
    let (binding, mut inventory) = if let Some(host) = &host {
        let workspace = host.lock().await;
        (workspace.binding(), workspace.inventory())
    } else if let Some(mouse) = &mouse {
        let workspace = mouse.lock().await;
        (workspace.binding(), workspace.inventory())
    } else if let Some(spacewars) = &spacewars {
        let workspace = spacewars.lock().await;
        (workspace.binding(), workspace.inventory())
    } else if let Some(pmttm) = &pmttm {
        let workspace = pmttm.lock().await;
        (workspace.binding(), workspace.inventory())
    } else if let Some(devbot) = &devbot {
        let workspace = devbot.lock().await;
        (workspace.binding(), workspace.inventory())
    } else {
        (
            json!({"profile":"project-docker-v1","root":directory.as_ref().unwrap().root(),"limits":limits,"image":image,"bridge":docker::BRIDGE_SHA256,"project_disk_quota":null}),
            playtime_chat::environment::inventory(&image, &root)?,
        )
    };
    if use_scratchpad && args.preset != Preset::Mouse {
        inventory.push_str(
            " Sandboxed Python 3 scratchpad enabled (`scratch_run`, `scratch_files`; /scratch RW, /in RO; no network).",
        );
    }
    let config = config(&args, &lock, &binding, inventory, limits.as_ref())?;
    let earlier = lock.earlier_fingerprint()?;
    let overrides = explicit_limits(&args)?;
    // A saved session is resumed, inspected or forked under the binding and limits
    // it was saved with.
    let saved = [
        &args.inspect_interrupted,
        &args.recover_compaction,
        &args.recover_interrupted,
    ]
    .into_iter()
    .flatten()
    .next()
    .cloned()
    .or_else(|| {
        (!local_selection && session_path.join("config.json").exists())
            .then(|| session_path.clone())
    });
    let config = match &saved {
        Some(path) => {
            playtime_chat::sessions::resume_config(&config, earlier.as_ref(), &overrides, path)
        }
        None => config,
    };
    config.validate()?;
    if let Some(source) = &args.inspect_interrupted {
        let report = Session::inspect_interrupted(source, &config)?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }
    if local_selection {
        let entries =
            playtime_chat::sessions::catalog(&private, &config, earlier.as_ref(), &overrides)?;
        if args.list_sessions {
            println!("{}", serde_json::to_string(&entries)?);
        } else {
            eprintln!(
                "Playtime sessions — {}\nModel: {}\nAgent prompt: {}\nPreset: {}",
                clean(&root.display().to_string()),
                clean(&lock.identity.model),
                args.agent_prompt.name(),
                match args.preset {
                    Preset::CodingHost => "coding-host",
                    Preset::Mouse => "mouse",
                    Preset::Spacewars => "spacewars",
                    Preset::Pmttm => "pmttm",
                    Preset::Devbot => "devbot",
                    Preset::Workshop => "workshop",
                }
            );
            let choice = playtime_chat::sessions::select(
                &entries,
                &config,
                earlier.as_ref(),
                &overrides,
                &mut io::stdin().lock(),
                &mut io::stderr().lock(),
            )?;
            println!("{}", serde_json::to_string(&choice)?);
        }
        return Ok(0);
    }
    let mut client = Client::new(
        Endpoint::parse(args.endpoint.as_deref().ok_or("missing endpoint")?)?,
        lock,
        Default::default(),
    )?;
    client
        .verify(
            Instant::now() + Duration::from_secs(20),
            &CancellationToken::new(),
        )
        .await?;
    let model = Arc::new(Mutex::new(Model {
        client,
        fenced: false,
    }));
    let docker_backend = if uses_docker {
        let transport = Arc::new(Cli::resolve(
            std::path::Path::new("/usr/bin/docker"),
            std::path::Path::new("/var/run/docker.sock"),
            &private.join(format!("docker-{}", Token::generate()?.expose())),
        )?);
        let engine = docker::Engine::connect(
            transport,
            Instant::now() + Duration::from_secs(20),
            CancellationToken::new(),
        )
        .await?;
        let ready = engine
            .readiness(
                &image_bytes,
                Instant::now() + Duration::from_secs(20),
                CancellationToken::new(),
            )
            .await?;
        Some((engine, ready))
    } else {
        None
    };
    let is_new_session = args.recover_compaction.is_some()
        || args.recover_interrupted.is_some()
        || !session_path.join("config.json").exists();
    let (initial_session, recovered_input) = {
        let p = session_path.clone();
        let c = config.clone();
        let source = args.recover_compaction.clone();
        let interrupted = args.recover_interrupted.clone();
        let acknowledged = args.acknowledge_uncertain_tools;
        tokio::task::spawn_blocking(move || {
            if let Some(source) = source {
                let recovered = Session::recover_compaction(&source, &p, c)?;
                Ok::<_, io::Error>((recovered.session, Some(recovered.pending_input)))
            } else if let Some(source) = interrupted {
                if std::fs::canonicalize(&source).ok().as_deref() == Some(p.as_path()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "recovery destination session must differ from the interrupted source",
                    ));
                }
                Session::recover_interrupted(&source, &p, c, acknowledged)
                    .map(|session| (session, None))
            } else if p.join("config.json").exists() {
                Session::open(&p, &c).map(|session| (session, None))
            } else {
                Session::create(&p, c).map(|session| (session, None))
            }
        })
        .await??
    };
    if is_new_session {
        if host.is_some() {
            PrivateDirectory::open(&session_path, false)?
                .write_new("host-execution.json", &serde_json::to_vec(&binding)?)?;
        } else if mouse.is_some() {
            PrivateDirectory::open(&session_path, false)?
                .write_new("mouse-execution.json", &serde_json::to_vec(&binding)?)?;
        } else if spacewars.is_some() {
            PrivateDirectory::open(&session_path, false)?
                .write_new("spacewars-execution.json", &serde_json::to_vec(&binding)?)?;
        } else if pmttm.is_some() {
            PrivateDirectory::open(&session_path, false)?
                .write_new("pmttm-execution.json", &serde_json::to_vec(&binding)?)?;
        } else if devbot.is_some() {
            PrivateDirectory::open(&session_path, false)?
                .write_new("devbot-execution.json", &serde_json::to_vec(&binding)?)?;
        } else {
            playtime_chat::environment::save(&session_path, &image_bytes)?;
        }
    }
    if let Some(report) = initial_session.pending_recovery() {
        eprintln!(
            "{}\nRecovered into a new session; the source is unchanged. Enter a fresh instruction when ready. No commands or messages have been replayed.",
            clean(&report.context()?)
        );
    }
    let mut session = Some(initial_session);
    eprintln!(
        "Playtime chat — {}\nSession: {}\nAgent prompt: {}\nPreset: {}\nContext: {} tokens. Tools: {}. /help for commands.",
        root.display(),
        session_path.display(),
        args.agent_prompt.name(),
        match args.preset {
            Preset::CodingHost => "coding-host",
            Preset::Mouse => "mouse",
            Preset::Spacewars => "spacewars",
            Preset::Pmttm => "pmttm",
            Preset::Devbot => "devbot",
            Preset::Workshop => "workshop",
        },
        config.execution.limits.context_tokens,
        match args.preset {
            Preset::CodingHost => "host coding; normal user filesystem/network access",
            Preset::Mouse => "Mouse rover multimodal tools (motion gated)",
            Preset::Spacewars => "Space Wars CLI & training tools (app/training mutations gated)",
            Preset::Pmttm => "Prusa CORE One+ multimodal tools via pmttmd (print control gated)",
            Preset::Devbot => "Devbot operator advisor (read-only + frozen preview proposals)",
            Preset::Workshop => "Docker, no network",
        }
    );
    if let Some(input) = recovered_input {
        eprintln!(
            "Recovered completed history into a new session; the failed source is unchanged.\nPending message (submit again when ready): {}",
            clean(&input)
        );
    }
    let headless = args.prompt.is_some();
    let mut first = args.prompt.clone();
    let mut input = if headless {
        None
    } else {
        Some(Console::new()?)
    };
    let mut output = Output::new(
        io::stdout(),
        io::stderr(),
        args.json,
        !args.stream && io::stdout().is_terminal() && io::stderr().is_terminal(),
    );
    let mut one_shot_outcome = "failed";
    let result: Result<Option<PathBuf>> = async {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            let prompt = if headless {
                first.take()
            } else {
                read_prompt(input.as_mut().unwrap(), &shutdown, &mut output).await?
            };
            let Some(prompt) = prompt else {
                break;
            };
            if let Some(ws) = &mouse {
                ws.lock().await.set_mission(&prompt);
            }
            let effects = if let Some(host) = &host {
                ChatEffects::Host(playtime_chat::host::HostEffects { inner: ModelEffects(model.clone()), workspace: host.clone() })
            } else if let Some(mouse) = &mouse {
                ChatEffects::Mouse(playtime_chat::mouse::MouseEffects { inner: ModelEffects(model.clone()), workspace: mouse.clone() })
            } else if let Some(spacewars) = &spacewars {
                ChatEffects::Spacewars(playtime_chat::spacewars::SpacewarsEffects { inner: ModelEffects(model.clone()), workspace: spacewars.clone() })
            } else if let Some(pmttm) = &pmttm {
                ChatEffects::Pmttm(playtime_chat::pmttm::PmttmEffects { inner: ModelEffects(model.clone()), workspace: pmttm.clone() })
            } else if let Some(devbot) = &devbot {
                ChatEffects::Devbot(playtime_chat::devbot::DevbotEffects { inner: ModelEffects(model.clone()), workspace: devbot.clone() })
            } else {
            let (engine, ready) = docker_backend.as_ref().unwrap();
            let directory = directory.as_ref().unwrap();
            let owner = docker::Ownership {
                service: "playtime-chat".into(),
                run: format!("turn-{}", docker::Ownership::random_nonce()?),
                grant: "interactive-project".into(),
                invocation: docker::Ownership::random_nonce()?,
                nonce: docker::Ownership::random_nonce()?,
                daemon: engine.identity().clone(),
            };
            let (ready, directory, limits, private) = (
                ready.clone(),
                directory.clone(),
                limits.as_ref().unwrap().clone(),
                private.clone(),
            );
            let wall = config.execution.limits.wall_seconds.get();
            let workspace = tokio::task::spawn_blocking(move || {
                ProjectWorkspace::new(
                    ready,
                    owner,
                    directory,
                    limits,
                    docker::WorkDeadline::after(Duration::from_secs(wall))?,
                    Arc::new(Journal(private)),
                )
            })
            .await??;
            ChatEffects::Docker(Box::new(NativeEffects {
                model: model.clone(),
                workspace,
                output_bytes: args.output_bytes,
                return_overhead: Duration::from_secs(1),
            }))
            };
            let effects = if let Some(scratch) = &standalone_scratchpad {
                ChatEffects::Scratchpad(playtime_chat::scratchpad::ScratchpadEffects {
                    inner: Box::new(effects),
                    scratchpad: scratch.clone(),
                })
            } else {
                effects
            };
            let effects = Arc::new(Mutex::new(effects));
            let (tx, mut rx) = runtime::events();
            let cancel = shutdown.child_token();
            let interrupt_cancel = cancel.clone();
            let interrupt_watch = tokio::spawn(async move {
                tokio::select! {
                    _=tokio::signal::ctrl_c()=>interrupt_cancel.cancel(),
                    _=interrupt_cancel.cancelled()=>(),
                }
            });
            let mut task = tokio::spawn(runtime::run_turn(
                session.take().ok_or("session is not resumable")?,
                prompt,
                effects,
                tx,
                cancel.clone(),
            ));
            let mut refresh = tokio::time::interval(Duration::from_millis(100));
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut input_open = !headless;
            let mut shutting_down = false;
            let mut leave_after_turn = false;
            let mut requested_stop = false;
            let mut typed = String::new();
            let completed = loop {
                tokio::select! {
                    event=rx.recv()=>if let Some(event)=event {if let Err(error)=output.render(&event){cancel.cancel();note!("output failed: {error}");}}else{break task.await??;},
                    result=&mut task=>{while let Some(event)=rx.recv().await {output.render(&event)?;}break result??;},
                    _=tokio::signal::ctrl_c()=>{requested_stop=true;cancel.cancel();let _=output.notice("Stopping; waiting for owned cleanup...",true);},
                    _=shutdown.cancelled(),if !shutting_down=>{shutting_down=true;cancel.cancel();let _=output.notice("Stopping; waiting for owned cleanup...",true);},
                    _=refresh.tick()=>{
                        let columns=rustix::termios::tcgetwinsize(io::stderr()).map_or(80,|size|if size.ws_col == 0 {80} else {usize::from(size.ws_col)});
                        if let Err(error)=output.tick(columns) {cancel.cancel();note!("output failed: {error}");}
                    },
                    key=async { input.as_mut().unwrap().recv().await },if input_open=>match key {
                        Err(error)=>{let _=output.notice(&format!("Input failed: {error}"),true);input_open=false;leave_after_turn=true;cancel.cancel();},
                        Ok(key)=>match key {
                        Some(Key::Escape | Key::Interrupt)=>{requested_stop=true;cancel.cancel();let _=output.notice("Stopping; waiting for owned cleanup...",true);},
                        Some(Key::Text(text))=>{if typed.len()+text.len()<=playtime_engine::chat::MAX_USER_BYTES {typed.push_str(&text);}},
                        Some(Key::Backspace)=>{typed.pop();},
                        event @ Some(Key::Line(_)|Key::Enter)=>{
                            let line=if let Some(Key::Line(line))=event {line} else {std::mem::take(&mut typed)};
                            if matches!(line.trim(),"/stop"|"/quit"|"/exit") {leave_after_turn=line.trim()!="/stop";requested_stop=true;cancel.cancel();let _=output.notice("Stopping; waiting for owned cleanup...",true);}
                            else {let _=output.notice("A turn is running. Press Escape to stop it; submit your next message after cleanup.",false);}
                        },
                        None|Some(Key::Eof)=>{input_open=false;leave_after_turn=true;cancel.cancel();let _=output.notice("Input closed; waiting for owned cleanup...",true);},
                        Some(Key::Warning(warning))=>{let _=output.notice(&warning,false);},
                        _=>(),
                        },
                    },
                }
            };
            interrupt_watch.abort();
            one_shot_outcome = match completed.result.reason {
                playtime_core::StopReason::AgentFinished => "completed",
                playtime_core::StopReason::Interrupted => "cancelled",
                playtime_core::StopReason::WallLimit => "timed_out",
                _ => "failed",
            };
            output.finish(completed.result.reason != playtime_core::StopReason::AgentFinished)?;
            session = completed.session;
            if session.is_none() && requested_stop && !headless && !leave_after_turn && !shutdown.is_cancelled()
                && completed.result.reason == playtime_core::StopReason::Interrupted {
                let source = session_path.clone();
                let destination = private.join(format!("session-{}", Token::generate()?.expose()));

                // The shared recovery audit requires terminal records, confirmed
                // tool cleanup and observed tool outcomes. Never replay this turn.
                match recover_stopped_turn(input.as_mut().unwrap(), &shutdown, &source, &destination, &config).await {
                    Ok(recovered) => {
                        if host.is_some() {
                            PrivateDirectory::open(&destination, false)?.write_new("host-execution.json", &serde_json::to_vec(&binding)?)?;
                        } else if mouse.is_some() {
                            PrivateDirectory::open(&destination, false)?.write_new("mouse-execution.json", &serde_json::to_vec(&binding)?)?;
                        } else if spacewars.is_some() {
                            PrivateDirectory::open(&destination, false)?.write_new("spacewars-execution.json", &serde_json::to_vec(&binding)?)?;
                        } else if pmttm.is_some() {
                            PrivateDirectory::open(&destination, false)?.write_new("pmttm-execution.json", &serde_json::to_vec(&binding)?)?;
                        } else if devbot.is_some() {
                            PrivateDirectory::open(&destination, false)?.write_new("devbot-execution.json", &serde_json::to_vec(&binding)?)?;
                        } else { playtime_chat::environment::save(&destination, &image_bytes)?; }
                        note!("Stopped. Completed history retained; partial changes may remain. No input or tools were replayed.\nSession: {}", destination.display());
                        session_path = destination;
                        session = Some(recovered);
                        input.as_mut().unwrap().discard_pending();
                        if model.lock().await.fenced {
                            if std::env::var_os("PLAYTIME_CHAT_RESTART_FILE").is_some() {
                                note!("Reconnecting once the inference owner confirms shutdown...");
                                return Ok(Some(session_path.clone()));
                            }
                            return Err(format!("remote inference needs owner shutdown before resuming --session {}",session_path.display()).into());
                        }
                    }
                    Err(error) => note!("Automatic continuation is unavailable: {}", clean(&error.to_string())),
                }
            }
            if session.is_none() {
                if completed.result.reason == playtime_core::StopReason::CompactionFailed {
                    note!(
                        "If this was the first call of the turn and its summary hit the output cap, use --recover-compaction {} with a larger --summary-tokens value. Recovery verifies the saved events and cleanup before creating a new session.",
                        session_path.display()
                    );
                }
                note!(
                    "Use the session picker recovery action, or --inspect-interrupted {} followed by --recover-interrupted with the same settings. Missing cleanup evidence stays blocked.",
                    session_path.display()
                );
                return Err(format!("turn stopped with {:?}; evidence retained at {}; no tools will be automatically replayed",completed.result.reason,session_path.display()).into());
            }
            if headless || leave_after_turn {
                break;
            }
        }
        Ok(None::<PathBuf>)
    }
    .await;
    if shutdown.is_cancelled() {
        one_shot_outcome = "cancelled";
    }
    let cleanup = if let Some(host) = &host {
        host.lock().await.close().await
    } else {
        Ok(())
    };
    // Report unresolved cleanup ahead of a failed receipt write. Without the
    // receipt, the launcher already reports the tools as unresolved.
    let receipt = args
        .completion_receipt
        .as_deref()
        .map_or(Ok(()), |path| -> Result<()> {
            oneshot::completion(
                path,
                args.launch_id.as_deref().ok_or("missing launch ID")?,
                args.prompt.as_deref().ok_or("missing one-shot prompt")?,
                one_shot_outcome,
                if cleanup.is_ok() {
                    "confirmed"
                } else {
                    "unresolved"
                },
                &session_path,
            )
        });
    cleanup?;
    receipt?;
    let restart = result?;
    if let Some(session) = restart {
        let path = PathBuf::from(
            std::env::var_os("PLAYTIME_CHAT_RESTART_FILE").ok_or("missing restart path")?,
        );
        let parent = PrivateDirectory::open(path.parent().ok_or("invalid restart path")?, false)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("invalid restart filename")?;
        parent.write_new(name, &serde_json::to_vec(&json!({"session":session}))?)?;
        Ok(75)
    } else {
        Ok(0)
    }
}

enum ChatEffects {
    Docker(Box<NativeEffects>),
    Host(playtime_chat::host::HostEffects<ModelEffects>),
    Mouse(playtime_chat::mouse::MouseEffects<ModelEffects>),
    Spacewars(playtime_chat::spacewars::SpacewarsEffects<ModelEffects>),
    Pmttm(playtime_chat::pmttm::PmttmEffects<ModelEffects>),
    Devbot(playtime_chat::devbot::DevbotEffects<ModelEffects>),
    Scratchpad(playtime_chat::scratchpad::ScratchpadEffects<Box<ChatEffects>>),
}
#[async_trait::async_trait]
impl Effects for ChatEffects {
    async fn execute(
        &mut self,
        effect: &playtime_engine::Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<serde_json::Value>,
    ) -> playtime_engine::Outcome {
        match self {
            Self::Docker(e) => e.execute(effect, deadline, cancel, chunks).await,
            Self::Host(e) => e.execute(effect, deadline, cancel, chunks).await,
            Self::Mouse(e) => e.execute(effect, deadline, cancel, chunks).await,
            Self::Spacewars(e) => e.execute(effect, deadline, cancel, chunks).await,
            Self::Pmttm(e) => e.execute(effect, deadline, cancel, chunks).await,
            Self::Devbot(e) => e.execute(effect, deadline, cancel, chunks).await,
            Self::Scratchpad(e) => e.execute(effect, deadline, cancel, chunks).await,
        }
    }
    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        match self {
            Self::Docker(e) => e.cleanup(deadline).await,
            Self::Host(e) => e.cleanup(deadline).await,
            Self::Mouse(e) => e.cleanup(deadline).await,
            Self::Spacewars(e) => e.cleanup(deadline).await,
            Self::Pmttm(e) => e.cleanup(deadline).await,
            Self::Devbot(e) => e.cleanup(deadline).await,
            Self::Scratchpad(e) => e.cleanup(deadline).await,
        }
    }
}
#[tokio::main]
async fn main() {
    let code = match main_run(Args::parse()).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("playtime-chat: {}", clean(&error.to_string()));
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod one_shot_arguments {
    use super::*;
    #[test]
    fn file_prompt_is_headless_and_cannot_select_saved_history() {
        let base = [
            "playtime-chat",
            "--endpoint",
            "http://127.0.0.1:1/v1",
            "--model-lock",
            "model.json",
            "--prompt-file",
            "prompt.md",
            "--json",
        ];
        assert!(Args::try_parse_from(base).is_ok());
        for extra in [
            ["--prompt", "inline"],
            ["--session", "old"],
            ["--recover-compaction", "old"],
            ["--recover-interrupted", "old"],
        ] {
            assert!(Args::try_parse_from(base.into_iter().chain(extra)).is_err());
        }
        assert!(
            Args::try_parse_from(
                base.into_iter()
                    .chain(["--completion-receipt", "receipt.json"])
            )
            .is_err()
        );
        assert!(
            Args::try_parse_from(base.into_iter().chain([
                "--completion-receipt",
                "receipt.json",
                "--launch-id",
                "launch-123"
            ]))
            .is_ok()
        );
    }
}

#[cfg(test)]
mod limit_arguments {
    use super::*;
    #[test]
    fn only_limits_given_explicitly_override_a_saved_session() {
        let base = [
            "playtime-chat",
            "--endpoint",
            "http://127.0.0.1:1/v1",
            "--model-lock",
            "model.json",
        ];
        let parse = |extra: &[&str]| {
            let args = Args::try_parse_from(base.iter().chain(extra)).unwrap();
            explicit_limits(&args).unwrap()
        };
        let tokens = |n: u64| Some(NonZeroU64::new(n).unwrap());
        assert_eq!(parse(&[]), Overrides::default());
        assert_eq!(
            parse(&["--tokens-per-call", "8192", "--wall-seconds", "900"]),
            Overrides {
                tokens_per_call: tokens(8192),
                wall_seconds: tokens(900),
                ..Default::default()
            }
        );
        // Compaction recovery always sets the new summary cap.
        let recover = ["--recover-compaction", "old"];
        assert_eq!(parse(&recover).summary_tokens, tokens(SUMMARY_TOKENS));
        let given = [&recover[..], &["--summary-tokens", "8192"]].concat();
        assert_eq!(parse(&given).summary_tokens, tokens(8192));
        let zero = Args::try_parse_from(base.iter().chain(&["--wall-seconds", "0"])).unwrap();
        assert!(explicit_limits(&zero).is_err());

        assert_eq!(default_summary_tokens(131_072, 16_384), 16_384);
        assert_eq!(default_summary_tokens(262_144, 16_384), 16_384);
        assert_eq!(default_summary_tokens(131_072, 8_192), 8_192);
        assert_eq!(default_summary_tokens(65_536, 16_384), 8_192);
        assert_eq!(default_summary_tokens(32_768, 16_384), 4_096);
    }

    #[test]
    fn devbot_preset_accepts_live_and_sim_flags_and_rejects_mixed_modes() {
        let live = [
            "playtime-chat",
            "--preset",
            "devbot",
            "--endpoint",
            "http://127.0.0.1:1/v1",
            "--model-lock",
            "model.json",
            "--devbot-url",
            "http://127.0.0.1:41001",
            "--devbot-token-file",
            "token",
            "--devbot-instance",
            "inst-1",
            "--devbot-project",
            "7d960776-ef99-49f6-9577-1f1d3478b890",
            "--session",
            "sess",
            "--prompt",
            "status",
            "--json",
        ];
        assert!(Args::try_parse_from(live).is_ok());

        let sim = [
            "playtime-chat",
            "--preset",
            "devbot",
            "--endpoint",
            "http://127.0.0.1:1/v1",
            "--model-lock",
            "model.json",
            "--devbot-sim",
            "--devbot-project",
            "7d960776-ef99-49f6-9577-1f1d3478b890",
            "--prompt",
            "status",
            "--json",
        ];
        assert!(Args::try_parse_from(sim).is_ok());

        // Mixing --devbot-url and --devbot-sim is rejected by clap.
        assert!(
            Args::try_parse_from(
                sim.into_iter()
                    .chain(["--devbot-url", "http://127.0.0.1:1"])
            )
            .is_err()
        );
    }
}
