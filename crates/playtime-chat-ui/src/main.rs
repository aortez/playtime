//! Standalone desktop GUI for Playtime Operator Chat (`playtime-chat --json`).

use clap::{Parser, ValueEnum};
use playtime_chat_ui::{
    ChatConfigView, ChatPanel, ChatPreset, ChatTheme, EndpointSource, MotionMode,
    MouseRunnerConfig, PlaytimeRunner, RunnerConfig, SpacewarsAuthority, SpacewarsRunnerConfig,
    default_state_dir, derive_lock_label, resolve_launcher, resolve_playtime_chat_bin,
};
use std::{path::PathBuf, process::ExitCode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum PresetArg {
    Mouse,
    Spacewars,
    Pmttm,
    Workshop,
    CodingHost,
    Devbot,
}

impl From<PresetArg> for ChatPreset {
    fn from(p: PresetArg) -> Self {
        match p {
            PresetArg::Mouse => Self::Mouse,
            PresetArg::Spacewars => Self::Spacewars,
            PresetArg::Pmttm => Self::Pmttm,
            PresetArg::Workshop => Self::Workshop,
            PresetArg::CodingHost => Self::CodingHost,
            PresetArg::Devbot => Self::Devbot,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Native egui Operator Chat client for Playtime (mouse, spacewars, workshop, coding-host, devbot)"
)]
struct Args {
    /// Target playtime-chat preset (defaults to `mouse` or `spacewars` when their target flags are passed).
    #[arg(long, value_enum)]
    preset: Option<PresetArg>,

    /// Managed launcher profile to hold via run-strata.py (e.g. mario-glimmer15-q4xl-vl-3090).
    #[arg(long, conflicts_with_all = ["endpoint", "demo"])]
    profile: Option<String>,

    /// Path to run-strata.py launcher script (auto-discovered if omitted).
    #[arg(long)]
    launcher: Option<PathBuf>,

    /// Already-held verified inference endpoint URL (e.g. http://127.0.0.1:8092/v1).
    #[arg(long, requires = "model_lock", conflicts_with = "demo")]
    endpoint: Option<String>,

    /// Reviewed model lock file matching --endpoint.
    #[arg(long, requires = "endpoint")]
    model_lock: Option<PathBuf>,

    /// Optional display label for the model pill when using --endpoint.
    #[arg(long)]
    profile_label: Option<String>,

    /// Run offline demo preview without connecting to a model server.
    #[arg(long)]
    demo: bool,

    /// Path to the `playtime-chat` binary (auto-discovered beside this binary if omitted).
    #[arg(long)]
    playtime_chat: Option<PathBuf>,

    /// Live Mouse rover HTTP URL (e.g. http://mouse.local:7421).
    #[arg(long, conflicts_with = "mouse_sim")]
    mouse_url: Option<String>,

    /// Local pmttmd HTTP URL (e.g. http://127.0.0.1:7431), for --preset pmttm.
    #[arg(long)]
    pmttm_url: Option<String>,

    /// Use the deterministic simulated Mouse rover (--preset mouse).
    #[arg(long)]
    mouse_sim: bool,

    /// Start the simulated Mouse rover unplugged/discharging (--mouse-sim).
    #[arg(long, requires = "mouse_sim")]
    mouse_sim_unplugged: bool,

    /// Use a fixed forward camera in the simulated Mouse room (--mouse-sim).
    #[arg(long, requires = "mouse_sim")]
    mouse_sim_fixed_camera: bool,

    /// Start Mouse sessions with autonomous bounded motion armed (default: read-only).
    #[arg(long)]
    allow_motion: bool,

    /// Optional explicit path for Mouse's durable cross-session memory.json.
    #[arg(long)]
    memory_file: Option<PathBuf>,

    /// Overhead arena camera source for --preset mouse (`auto`, `off`, loopback bridge URL, or helper path).
    #[arg(long)]
    arena_cam: Option<String>,

    /// Live Space Wars Unix control socket (default: /tmp/spacewars-control.sock).
    #[arg(long, conflicts_with = "spacewars_sim")]
    spacewars_socket: Option<PathBuf>,

    /// Remote Space Wars trainer address (e.g. framework.local:7878).
    #[arg(long, conflicts_with = "spacewars_sim")]
    training_remote: Option<String>,

    /// Use the deterministic simulated Space Wars app + trainer (--preset spacewars).
    #[arg(long)]
    spacewars_sim: bool,

    /// Optional explicit path to `spacewars-cli` (--preset spacewars).
    #[arg(long)]
    spacewars_cli: Option<PathBuf>,

    /// Optional explicit path to `engine-agent` (--preset spacewars).
    #[arg(long)]
    engine_agent: Option<PathBuf>,

    /// Optional explicit path to `engine-client` (--preset spacewars, for stage-play filming).
    #[arg(long)]
    engine_client: Option<PathBuf>,

    /// Output directory for rendered stage-play MP4s (--preset spacewars; overrides SPACEWARS_FILM_DIR).
    #[arg(long, conflicts_with = "spacewars_sim")]
    spacewars_film_dir: Option<PathBuf>,

    /// Start Space Wars sessions with live app/UI/Clock controls armed (default: read-only).
    #[arg(long)]
    allow_app_control: bool,

    /// Start Space Wars sessions with direct training queue mutations enabled (default: confirm).
    #[arg(long)]
    allow_training_mutations: bool,

    /// Workspace path passed to `playtime-chat --workspace`.
    #[arg(long, default_value = ".")]
    workspace: PathBuf,

    /// Private UI chat session directory (default: ~/.local/state/playtime-chat-ui).
    #[arg(long)]
    state_dir: Option<PathBuf>,

    /// Extra trailing arguments forwarded to `playtime-chat`.
    #[arg(last = true)]
    extra_args: Vec<String>,
}

struct ChatApp {
    panel: ChatPanel,
    runner: PlaytimeRunner,
    theme_applied: bool,
}

impl ChatApp {
    fn new(ctx: egui::Context, config: RunnerConfig) -> Self {
        let theme = ChatTheme::default();
        theme.apply(&ctx);
        let runner = PlaytimeRunner::start(config, Some(ctx));
        let panel = ChatPanel::new(ChatConfigView::default()).with_theme(theme);
        Self {
            panel,
            runner,
            theme_applied: true,
        }
    }
}

impl eframe::App for ChatApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.theme_applied {
            self.panel.theme.apply(ui.ctx());
            self.theme_applied = true;
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(self.panel.theme.bg_canvas)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show_inside(ui, |ui| {
                self.panel.show(ui, &mut self.runner);
            });
    }
}

fn build_runner_config(args: Args) -> Result<RunnerConfig, String> {
    let has_spacewars_flags = args.spacewars_socket.is_some()
        || args.training_remote.is_some()
        || args.spacewars_sim
        || args.spacewars_cli.is_some()
        || args.engine_agent.is_some()
        || args.engine_client.is_some()
        || args.spacewars_film_dir.is_some()
        || args.allow_app_control
        || args.allow_training_mutations;
    let preset = match args.preset {
        Some(p) => ChatPreset::from(p),
        None if args.mouse_url.is_some() || args.mouse_sim => ChatPreset::Mouse,
        None if has_spacewars_flags => ChatPreset::Spacewars,
        None if args.pmttm_url.is_some() => ChatPreset::Pmttm,
        None => ChatPreset::Workshop,
    };

    let endpoint_source = if args.demo {
        EndpointSource::Demo
    } else if let Some(profile) = args.profile {
        let launcher = resolve_launcher(args.launcher)?;
        EndpointSource::ProfileHold { profile, launcher }
    } else if let (Some(endpoint), Some(model_lock)) = (args.endpoint, args.model_lock) {
        let profile_label = args
            .profile_label
            .unwrap_or_else(|| derive_lock_label(&model_lock));
        EndpointSource::Direct {
            endpoint,
            model_lock,
            profile_label,
        }
    } else {
        return Err(
            "choose one endpoint mode: --profile <name>, --endpoint <url> --model-lock <file>, or --demo"
                .to_owned(),
        );
    };

    if preset == ChatPreset::Mouse && !args.demo && args.mouse_url.is_none() && !args.mouse_sim {
        return Err(
            "--preset mouse requires either --mouse-url http://mouse.local:7421 or --mouse-sim"
                .to_owned(),
        );
    }

    let mut extra_args = args.extra_args;
    if let Some(url) = args.pmttm_url {
        extra_args.push("--pmttm-url".into());
        extra_args.push(url);
    }

    Ok(RunnerConfig {
        preset,
        endpoint_source,
        playtime_chat_bin: resolve_playtime_chat_bin(args.playtime_chat),
        workspace: args.workspace,
        state_dir: args.state_dir.unwrap_or_else(default_state_dir),
        mouse: MouseRunnerConfig {
            url: args.mouse_url,
            sim: args.mouse_sim,
            sim_unplugged: args.mouse_sim_unplugged,
            sim_fixed_camera: args.mouse_sim_fixed_camera,
            initial_motion_mode: if args.allow_motion {
                MotionMode::Armed
            } else {
                MotionMode::ReadOnly
            },
            memory_file: args.memory_file,
            arena_cam: args.arena_cam,
        },
        spacewars: SpacewarsRunnerConfig {
            socket: args.spacewars_socket,
            training_remote: args.training_remote,
            spacewars_cli: args.spacewars_cli,
            engine_agent: args.engine_agent,
            engine_client: args.engine_client,
            film_dir: args.spacewars_film_dir,
            sim: args.spacewars_sim,
            initial_authority: SpacewarsAuthority {
                app_control: args.allow_app_control,
                training_mutations: args.allow_training_mutations,
            },
        },
        extra_args,
        show_close_button: false,
    })
}

fn main() -> ExitCode {
    let args = Args::parse();
    let config = match build_runner_config(args) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("playtime-chat-ui: {err}");
            return ExitCode::from(2);
        }
    };
    let window_title = if config.preset == ChatPreset::Mouse && config.mouse.sim {
        "Playtime — Mouse Sim Chat".to_owned()
    } else if config.preset == ChatPreset::Spacewars && config.spacewars.sim {
        "Playtime — Space Wars Sim Chat".to_owned()
    } else {
        format!("Playtime — {}", config.preset.display_title())
    };
    let res = eframe::run_native(
        &window_title,
        eframe::NativeOptions {
            renderer: eframe::Renderer::Wgpu,
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([680.0, 920.0])
                .with_min_inner_size([420.0, 520.0]),
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(ChatApp::new(cc.egui_ctx.clone(), config)))),
    );
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("playtime-chat-ui error: {err}");
            ExitCode::FAILURE
        }
    }
}
