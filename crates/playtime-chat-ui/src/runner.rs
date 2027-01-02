//! Subprocess `playtime-chat --json` session runner, Strata/llama-server hold
//! manager, and Mouse read-only motion proposal execution.
//!
//! Uses zero `unsafe` code (process-group isolation via std `CommandExt::process_group`
//! and kernel-verified `pidfd` signaling on Linux).

use crate::{
    autonomy::{BehaviorConfig, MissionSnapshot, MissionState, MissionStatus, StepDecision},
    journal::{JournalSnapshot, JournalStore},
    memory::{
        DurableMemoryStore, build_snapshot, compose_prompt_with_memory,
        fixtures_dir_for_memory_file, load_fixture_entries, save_custom_fixture,
    },
    model::{
        ChatConfigView, ChatContextSummary, ChatSessionSummary, ChatTurn, MotionMode,
        MouseSpatialAnnotation, ProposalCard, ProposalStatus, ScratchFileView, ScratchSnapshot,
        SpacewarsAuthority, SurveyStopAnnotation, ToolStatus, ToolTrace, TurnImage, TurnStatus,
        TurnTelemetry, TurnUsage,
    },
    panel::{ChatBackend, ChatCommand, ChatEvent},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;
const MAX_DETAIL_CHARS: usize = 1600;
const HOLD_RELEASE: &[u8] = b"release\n";

/// Target `playtime-chat --preset` supported by [`PlaytimeRunner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChatPreset {
    Mouse,
    Spacewars,
    Pmttm,
    Workshop,
    CodingHost,
    Devbot,
}

impl ChatPreset {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Mouse => "mouse",
            Self::Spacewars => "spacewars",
            Self::Pmttm => "pmttm",
            Self::Workshop => "workshop",
            Self::CodingHost => "coding-host",
            Self::Devbot => "devbot",
        }
    }

    pub fn display_title(self) -> &'static str {
        match self {
            Self::Mouse => "Mouse Chat",
            Self::Spacewars => "Space Wars Chat",
            Self::Pmttm => "PMTTM Chat",
            Self::Workshop => "Workshop Chat",
            Self::CodingHost => "Coding Chat",
            Self::Devbot => "Operator Chat",
        }
    }

    pub fn assistant_name(self) -> &'static str {
        match self {
            Self::Mouse => "Mouse",
            Self::Spacewars => "Space Wars",
            Self::Pmttm => "PMTTM",
            Self::Workshop => "Playtime Workshop",
            Self::CodingHost => "Playtime Coding",
            Self::Devbot => "Devbot Advisor",
        }
    }
}

/// How the runner obtains a verified inference endpoint.
#[derive(Clone, Debug)]
pub enum EndpointSource {
    /// Connect to an already-held verified endpoint and lock file.
    Direct {
        endpoint: String,
        model_lock: PathBuf,
        profile_label: String,
    },
    /// Acquire and hold a profile through Playtime's `run-strata.py --hold`.
    ProfileHold { profile: String, launcher: PathBuf },
    /// Offline interactive demo mode (no model server required).
    Demo,
}

/// Mouse-specific runner options (`--preset mouse`).
#[derive(Clone, Debug)]
pub struct MouseRunnerConfig {
    pub url: Option<String>,
    pub sim: bool,
    pub sim_unplugged: bool,
    pub sim_fixed_camera: bool,
    pub initial_motion_mode: MotionMode,
    pub memory_file: Option<PathBuf>,
    /// Optional `--arena-cam` spec forwarded to `playtime-chat` (e.g. `off`, `auto`,
    /// `http://127.0.0.1:<port>` desktop bridge, or helper binary path).
    pub arena_cam: Option<String>,
}

impl Default for MouseRunnerConfig {
    fn default() -> Self {
        Self {
            url: None,
            sim: false,
            sim_unplugged: false,
            sim_fixed_camera: false,
            initial_motion_mode: MotionMode::ReadOnly,
            memory_file: None,
            arena_cam: None,
        }
    }
}

/// Space Wars-specific runner options (`--preset spacewars`).
#[derive(Clone, Debug, Default)]
pub struct SpacewarsRunnerConfig {
    pub socket: Option<PathBuf>,
    pub training_remote: Option<String>,
    pub spacewars_cli: Option<PathBuf>,
    pub engine_agent: Option<PathBuf>,
    pub engine_client: Option<PathBuf>,
    pub film_dir: Option<PathBuf>,
    pub sim: bool,
    pub initial_authority: SpacewarsAuthority,
}

/// Complete configuration for [`PlaytimeRunner`].
#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub preset: ChatPreset,
    pub endpoint_source: EndpointSource,
    pub playtime_chat_bin: PathBuf,
    pub workspace: PathBuf,
    pub state_dir: PathBuf,
    pub mouse: MouseRunnerConfig,
    pub spacewars: SpacewarsRunnerConfig,
    pub extra_args: Vec<String>,
    pub show_close_button: bool,
}

impl RunnerConfig {
    /// Extract `--pmttm-url <url>` from `extra_args` (defaults to local `pmttmd`).
    pub fn pmttm_url(&self) -> String {
        let mut iter = self.extra_args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--pmttm-url"
                && let Some(val) = iter.next()
                && !val.trim().is_empty()
            {
                return val.trim().trim_end_matches('/').to_owned();
            }
            if let Some(rest) = arg.strip_prefix("--pmttm-url=")
                && !rest.trim().is_empty()
            {
                return rest.trim().trim_end_matches('/').to_owned();
            }
        }
        "http://127.0.0.1:7431".to_owned()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionMeta {
    version: u8,
    id: String,
    title: String,
    created_at: String,
    updated_at: String,
    playtime_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recover_from_playtime_dir: Option<String>,
    #[serde(default)]
    recovery_generation: u32,
    #[serde(default)]
    needs_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    motion_mode: Option<MotionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spacewars_authority: Option<SpacewarsAuthority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_injected_memory_sig: Option<String>,
    #[serde(default)]
    turns: Vec<String>,
}

struct ActiveHold {
    child: Option<Child>,
    #[cfg(target_os = "linux")]
    pidfd: Option<rustix::fd::OwnedFd>,
    stdin: Option<std::process::ChildStdin>,
}

impl ActiveHold {
    fn release(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(HOLD_RELEASE);
            let _ = stdin.flush();
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => {}
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    // Ownership lost (e.g. ECHILD): never escalate to raw numeric kill.
                    Err(_) => return,
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            #[cfg(target_os = "linux")]
            {
                if let Some(ref fd) = self.pidfd
                    && matches!(
                        signal_verified_child_pidfd(fd, rustix::process::Signal::KILL),
                        Ok(PidfdSignalOutcome::Signaled)
                    )
                {
                    let reap_deadline = Instant::now() + Duration::from_secs(2);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) => return,
                            Ok(None) => {}
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => return,
                        }
                        if Instant::now() >= reap_deadline {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                handoff_unresolved_ui_child(child, None);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

impl Drop for ActiveHold {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone, Debug)]
struct ResolvedEndpoint {
    endpoint: String,
    model_lock: PathBuf,
    profile_label: String,
}

struct ActiveTurnHandle {
    cancel: Arc<AtomicBool>,
}

enum WorkerMsg {
    HoldReady {
        resolved: ResolvedEndpoint,
        hold: ActiveHold,
    },
    HoldStatus(String),
    HoldFailed(String),
    TurnEvent(ChatEvent),
    TurnDone {
        session_id: String,
        turn: ChatTurn,
        context: Option<ChatContextSummary>,
        forked_ready: bool,
        injected_memory_sig: Option<String>,
    },
    ProposalStatus {
        session_id: String,
        turn_id: String,
        card: ProposalCard,
    },
    EmergencyStopResult(Result<String, String>),
    ConfirmUnpluggedResult {
        result: Result<String, String>,
        confirmed: bool,
    },
    ClearPinsResult(Result<String, String>),
    PowerOffResult(Result<String, String>),
}

/// Local `playtime-chat --json` backend implementing [`ChatBackend`].
pub struct PlaytimeRunner {
    config: RunnerConfig,
    motion_mode: MotionMode,
    spacewars_authority: SpacewarsAuthority,
    resolved: Option<ResolvedEndpoint>,
    hold: Option<ActiveHold>,
    hold_banner: Option<String>,
    sessions: Vec<SessionMeta>,
    selected_session: Option<String>,
    active_turn: Option<ActiveTurnHandle>,
    /// Per-session unresolved-child counters decremented ONLY when the
    /// wait-only reaper confirms child exit, preventing overlapping turns or
    /// recovery while an unresolved subprocess may still be running (B1.4c).
    unresolved_children: HashMap<String, Arc<AtomicUsize>>,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    pending_events: Vec<ChatEvent>,
}

impl PlaytimeRunner {
    pub fn start(config: RunnerConfig, ctx: Option<egui::Context>) -> Self {
        let (tx, rx) = mpsc::channel();
        let motion_mode = config.mouse.initial_motion_mode;
        let spacewars_authority = config.spacewars.initial_authority;
        let mut runner = Self {
            config,
            motion_mode,
            spacewars_authority,
            resolved: None,
            hold: None,
            hold_banner: None,
            sessions: Vec::new(),
            selected_session: None,
            active_turn: None,
            unresolved_children: HashMap::new(),
            tx,
            rx,
            pending_events: Vec::new(),
        };
        runner.init(ctx);
        runner
    }

    fn session_fence(&mut self, sid: &str) -> Arc<AtomicUsize> {
        Arc::clone(self.unresolved_children.entry(sid.to_owned()).or_default())
    }

    fn has_unresolved_child(&self, sid: &str) -> bool {
        self.unresolved_children
            .get(sid)
            .is_some_and(|cnt| cnt.load(Ordering::Acquire) > 0)
    }

    fn init(&mut self, ctx: Option<egui::Context>) {
        if let Err(err) = ensure_private_dir(&self.config.state_dir) {
            self.pending_events
                .push(ChatEvent::Error(Some(format!("state dir error: {err}"))));
        }

        match self.config.endpoint_source.clone() {
            EndpointSource::Direct {
                endpoint,
                model_lock,
                profile_label,
            } => {
                self.resolved = Some(ResolvedEndpoint {
                    endpoint,
                    model_lock,
                    profile_label,
                });
            }
            EndpointSource::ProfileHold { profile, launcher } => {
                let banner = format!("Holding {profile}…");
                self.hold_banner = Some(banner.clone());
                self.pending_events
                    .push(ChatEvent::StatusBanner(Some(banner)));
                spawn_profile_hold(profile, launcher, self.tx.clone(), ctx);
            }
            EndpointSource::Demo => {
                self.resolved = Some(ResolvedEndpoint {
                    endpoint: "demo://offline".into(),
                    model_lock: PathBuf::new(),
                    profile_label: "demo-preview".into(),
                });
            }
        }

        self.load_sessions_from_disk();
        if matches!(self.config.endpoint_source, EndpointSource::Demo) && self.sessions.is_empty() {
            self.seed_demo_session();
        }
        self.push_config_event();
        self.push_memory_event();
        self.push_sessions_event();
        if let Some(sid) = self.selected_session.clone() {
            self.push_history_event(&sid);
        }
    }

    fn build_config_view(&self) -> ChatConfigView {
        let ready = self.resolved.is_some();
        let profile_label = self
            .resolved
            .as_ref()
            .map(|r| r.profile_label.clone())
            .or_else(|| match &self.config.endpoint_source {
                EndpointSource::ProfileHold { profile, .. } => Some(profile.clone()),
                EndpointSource::Direct { profile_label, .. } => Some(profile_label.clone()),
                EndpointSource::Demo => Some("demo-preview".into()),
            });
        let (title, authority_note, motion_mode, spacewars_authority, emergency_stop_available) =
            match self.config.preset {
                ChatPreset::Mouse => {
                    let (title, note) = if self.config.mouse.sim {
                        let note = match self.motion_mode {
                            MotionMode::ReadOnly => {
                                "Simulated rover (--mouse-sim) · Read-only (click Read-only above to arm motion)."
                            }
                            MotionMode::Armed => {
                                "Simulated rover (--mouse-sim) · Motion armed (no real hardware moves)."
                            }
                        };
                        ("Mouse Sim Chat".to_owned(), note.to_owned())
                    } else {
                        let target = self.config.mouse.url.as_deref().unwrap_or("live rover");
                        let note = match self.motion_mode {
                            MotionMode::ReadOnly => format!(
                                "Live rover ({target}) · Read-only (click Read-only above to arm motion)."
                            ),
                            MotionMode::Armed => format!(
                                "Live rover ({target}) · Motion armed under moused Reflex safety."
                            ),
                        };
                        (self.config.preset.display_title().to_owned(), note)
                    };
                    (
                        title,
                        note,
                        Some(self.motion_mode),
                        None,
                        self.config.mouse.url.is_some(),
                    )
                }
                ChatPreset::Spacewars => {
                    let auth = self.spacewars_authority;
                    let app_txt = if auth.app_control {
                        "App: Armed"
                    } else {
                        "App: Read-only"
                    };
                    let train_txt = if auth.training_mutations {
                        "Training: Auto"
                    } else {
                        "Training: Confirm"
                    };
                    let (title, target_desc) = if self.config.spacewars.sim {
                        (
                            "Space Wars Sim Chat".to_owned(),
                            "Simulated (--spacewars-sim)".to_owned(),
                        )
                    } else {
                        let remote = self
                            .config
                            .spacewars
                            .training_remote
                            .as_deref()
                            .unwrap_or("default trainer");
                        let sock = self
                            .config
                            .spacewars
                            .socket
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| "/tmp/spacewars-control.sock".into());
                        (
                            self.config.preset.display_title().to_owned(),
                            format!("App {sock} · Trainer {remote}"),
                        )
                    };
                    let note = format!("{target_desc} · {app_txt} · {train_txt}");
                    (title, note, None, Some(auth), false)
                }
                ChatPreset::Pmttm => {
                    let target = self.config.pmttm_url();
                    let note = match self.motion_mode {
                        MotionMode::ReadOnly => format!(
                            "Prusa CORE One+ ({target}) · Read-only (click Read-only above to arm print controls)."
                        ),
                        MotionMode::Armed => format!(
                            "Prusa CORE One+ ({target}) · Print control armed via pmttmd safety gates."
                        ),
                    };
                    (
                        self.config.preset.display_title().to_owned(),
                        note,
                        Some(self.motion_mode),
                        None,
                        true,
                    )
                }
                ChatPreset::Devbot => (
                    self.config.preset.display_title().to_owned(),
                    "Read + preview only. Every action needs your Confirm & Run.".into(),
                    None,
                    None,
                    false,
                ),
                ChatPreset::Workshop => (
                    self.config.preset.display_title().to_owned(),
                    "Playtime Docker workshop sandbox with auto-compaction.".into(),
                    None,
                    None,
                    false,
                ),
                ChatPreset::CodingHost => (
                    self.config.preset.display_title().to_owned(),
                    "Trusted host coding tools with auto-compaction.".into(),
                    None,
                    None,
                    false,
                ),
            };
        let composer_hint = match self.config.preset {
            ChatPreset::Mouse => {
                "Ask Mouse to look around, check vitals, inspect the map, or propose a drive…"
                    .into()
            }
            ChatPreset::Spacewars => {
                "Ask Space Wars to inspect training runs, take a screenshot, check Clock events, direct live actors, or propose queue/app actions…"
                    .into()
            }
            ChatPreset::Pmttm => {
                "Ask PMTTM to check the camera, inspect temps/progress, review runs, or start a print…"
                    .into()
            }
            ChatPreset::Devbot => {
                "Ask Devbot to inspect state, analyze a block, or prepare action cards…".into()
            }
            _ => "Ask Playtime to inspect files, run checks, or work on a task…".into(),
        };
        let empty_state_hint = match self.config.preset {
            ChatPreset::Mouse => {
                "Ask Mouse to inspect its surroundings, report battery/clearances, or suggest a safe move."
                    .into()
            }
            ChatPreset::Spacewars => {
                "Inspect live Space Wars screenshots, Clock events, live actors/leases, or remote training queues. Mutating actions queue Confirm & Run cards until toggled in the header."
                    .into()
            }
            ChatPreset::Pmttm => {
                "Ask PMTTM to inspect the CORE One+ build plate, check print progress, review past runs, or kick off a job."
                    .into()
            }
            _ => "Start a conversation below. Tool calls, thinking, and context usage stream live."
                .into(),
        };
        let notes_filename = match self.config.preset {
            ChatPreset::Mouse => Some("mouse-notes.md".into()),
            ChatPreset::Spacewars => Some("spacewars-notes.md".into()),
            ChatPreset::Pmttm => Some("pmttm-notes.md".into()),
            _ => None,
        };
        let is_pmttm = self.config.preset == ChatPreset::Pmttm;
        let is_mouse = self.config.preset == ChatPreset::Mouse;
        ChatConfigView {
            title,
            assistant_name: self.config.preset.assistant_name().into(),
            profile_label,
            authority_note,
            composer_hint,
            empty_state_hint,
            show_close_button: self.config.show_close_button,
            controls_enabled: ready,
            motion_mode,
            spacewars_authority,
            emergency_stop_available,
            emergency_stop_label: if is_pmttm {
                "STOP Print".into()
            } else {
                "STOP Rover".into()
            },
            emergency_stop_tooltip: if is_pmttm {
                "Immediately cancel/stop the active print job (POST /api/v1/job/stop)".into()
            } else {
                "Immediately send POST /stop to Mouse".into()
            },
            armed_mode_label: if is_pmttm {
                "Print armed".into()
            } else {
                "Motion armed".into()
            },
            armed_mode_tooltip: if is_pmttm {
                "Print control is armed for this chat (--allow-print). Click to disarm back to Read-only."
                    .into()
            } else {
                "Autonomous bounded motion is armed for this chat. Click to disarm back to Read-only."
                    .into()
            },
            readonly_mode_tooltip: if is_pmttm {
                "Click to arm print controls for the next turn in this chat (--allow-print).".into()
            } else {
                "Click to arm autonomous bounded motion for the next turn in this chat (--allow-motion)."
                    .into()
            },
            rover_hardware_controls_available: is_mouse && emergency_stop_available,
            notes_available: matches!(
                self.config.preset,
                ChatPreset::Mouse | ChatPreset::Spacewars | ChatPreset::Pmttm
            ),
            notes_filename,
            memory_available: is_mouse,
            scratch_available: self.scratchpad_enabled(),
            journal_available: true,
            behaviors_available: is_mouse,
        }
    }

    fn scratchpad_enabled(&self) -> bool {
        if self
            .config
            .extra_args
            .iter()
            .any(|a| a == "--no-scratchpad")
        {
            return false;
        }
        self.config.preset == ChatPreset::Mouse
            || self.config.extra_args.iter().any(|a| a == "--scratchpad")
    }

    fn push_config_event(&mut self) {
        self.pending_events
            .push(ChatEvent::ConfigUpdated(self.build_config_view()));
    }

    fn push_sessions_event(&mut self) {
        let summaries = self
            .sessions
            .iter()
            .map(|s| ChatSessionSummary {
                id: s.id.clone(),
                title: s.title.clone(),
                turns_count: s.turns.len() as u64,
                updated_at: Some(s.updated_at.clone()),
                badge: s
                    .motion_mode
                    .map(|m| match m {
                        MotionMode::ReadOnly => "Read-only".into(),
                        MotionMode::Armed => {
                            if self.config.preset == ChatPreset::Pmttm {
                                "Print armed".into()
                            } else {
                                "Motion armed".into()
                            }
                        }
                    })
                    .or_else(|| {
                        s.spacewars_authority.map(|a| {
                            format!(
                                "App:{} · Train:{}",
                                if a.app_control { "Armed" } else { "RO" },
                                if a.training_mutations {
                                    "Auto"
                                } else {
                                    "Confirm"
                                }
                            )
                        })
                    }),
                needs_recovery: s.needs_recovery,
                motion_mode: s.motion_mode,
            })
            .collect();
        self.pending_events.push(ChatEvent::SessionsListed {
            sessions: summaries,
            selected: self.selected_session.clone(),
        });
    }

    fn bucket_name(&self) -> &'static str {
        if self.config.preset == ChatPreset::Mouse && self.config.mouse.sim {
            "mouse-sim"
        } else if self.config.preset == ChatPreset::Spacewars && self.config.spacewars.sim {
            "spacewars-sim"
        } else {
            self.config.preset.cli_name()
        }
    }

    fn sessions_root(&self) -> PathBuf {
        self.config
            .state_dir
            .join(self.bucket_name())
            .join("sessions")
    }

    fn durable_memory_path(&self) -> Option<PathBuf> {
        if self.config.preset != ChatPreset::Mouse {
            return None;
        }
        Some(self.config.mouse.memory_file.clone().unwrap_or_else(|| {
            self.config
                .state_dir
                .join(self.bucket_name())
                .join("memory")
                .join("memory.json")
        }))
    }

    fn push_memory_event(&mut self) {
        if let Some(path) = self.durable_memory_path() {
            self.pending_events
                .push(ChatEvent::MemoryUpdated(build_snapshot(&path)));
        }
    }

    fn session_dir(&self, sid: &str) -> PathBuf {
        self.sessions_root().join(sid)
    }

    fn meta_path(&self, sid: &str) -> PathBuf {
        self.session_dir(sid).join("meta.json")
    }

    fn turn_path(&self, sid: &str, tid: &str) -> PathBuf {
        self.session_dir(sid)
            .join("turns")
            .join(format!("{tid}.json"))
    }

    fn load_sessions_from_disk(&mut self) {
        self.sessions.clear();
        let root = self.sessions_root();
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let meta_file = entry.path().join("meta.json");
            if let Ok(bytes) = fs::read(&meta_file)
                && let Ok(meta) = serde_json::from_slice::<SessionMeta>(&bytes)
            {
                self.sessions.push(meta);
            }
        }
        self.sessions
            .sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        if self.selected_session.is_none()
            && let Some(first) = self.sessions.first()
        {
            self.selected_session = Some(first.id.clone());
            if let Some(m) = first.motion_mode {
                self.motion_mode = m;
            }
            if let Some(a) = first.spacewars_authority {
                self.spacewars_authority = a;
            }
        }
    }

    fn create_session(&mut self, motion_mode: Option<MotionMode>) -> io::Result<SessionMeta> {
        let sid = new_unique_id("sess");
        let dir = self.session_dir(&sid);
        ensure_private_dir(&dir)?;
        ensure_private_dir(&dir.join("turns"))?;
        ensure_private_dir(&dir.join("playtime-state"))?;
        let now = now_rfc3339();
        let meta = SessionMeta {
            version: 1,
            id: sid.clone(),
            title: "New chat".into(),
            created_at: now.clone(),
            updated_at: now,
            playtime_dir: "playtime".into(),
            recover_from_playtime_dir: None,
            recovery_generation: 0,
            needs_recovery: false,
            motion_mode,
            spacewars_authority: (self.config.preset == ChatPreset::Spacewars)
                .then_some(self.spacewars_authority),
            last_injected_memory_sig: None,
            turns: Vec::new(),
        };
        write_atomic_private(&self.meta_path(&sid), &serde_json::to_vec_pretty(&meta)?)?;
        self.sessions.insert(0, meta.clone());
        self.selected_session = Some(sid);
        Ok(meta)
    }

    fn load_turns(&self, meta: &SessionMeta) -> Vec<ChatTurn> {
        let mut turns = Vec::with_capacity(meta.turns.len());
        for tid in &meta.turns {
            if let Ok(bytes) = fs::read(self.turn_path(&meta.id, tid))
                && let Ok(mut turn) = serde_json::from_slice::<ChatTurn>(&bytes)
            {
                // Reload persisted inline images stored alongside the turn using
                // a single-component ID guard, no-follow regular-file bounded
                // reader, and SHA-256 verification.
                let img_dir = self.session_dir(&meta.id).join("images");
                for img in &mut turn.images {
                    if !is_safe_image_id(&img.id) {
                        continue;
                    }
                    let ext = if img.mime.contains("png") {
                        "png"
                    } else {
                        "jpg"
                    };
                    let filename = format!("{}.{ext}", img.id);
                    if let Some(raw) = read_bounded_cached_image(&img_dir, &filename) {
                        let is_sha_id =
                            img.id.len() == 64 && img.id.bytes().all(|b| b.is_ascii_hexdigit());
                        if is_sha_id && !sha256_hex(&raw).eq_ignore_ascii_case(&img.id) {
                            continue;
                        }
                        img.bytes = raw;
                    }
                }
                turns.push(turn);
            }
        }
        turns
    }

    fn session_notes_path(&self, sid: &str) -> Option<PathBuf> {
        if !matches!(
            self.config.preset,
            ChatPreset::Mouse | ChatPreset::Spacewars | ChatPreset::Pmttm
        ) {
            return None;
        }
        let meta = self.sessions.iter().find(|s| s.id == sid)?;
        let sdir = self.session_dir(sid);
        if self.config.preset == ChatPreset::Pmttm {
            return Some(sdir.join("pmttm-notes.md"));
        }
        let pt_dir = sdir.join(&meta.playtime_dir);
        let recover_src = meta
            .recover_from_playtime_dir
            .as_deref()
            .map(|src| sdir.join(src));
        Some(resolve_preset_notes_path(
            self.config.preset,
            &sdir,
            &pt_dir,
            recover_src.as_deref(),
        ))
    }

    fn push_notes_event(&mut self, sid: &str) {
        if let Some(path) = self.session_notes_path(sid) {
            let content = fs::read_to_string(path).unwrap_or_default();
            self.pending_events.push(ChatEvent::NotesUpdated {
                session_id: sid.to_owned(),
                content,
            });
        }
    }

    fn session_scratch_root(&self, sid: &str) -> Option<PathBuf> {
        if !self.scratchpad_enabled() {
            return None;
        }
        if self.config.preset == ChatPreset::Mouse {
            let notes = self.session_notes_path(sid)?;
            Some(notes.parent()?.join("scratchpad"))
        } else {
            Some(self.session_dir(sid).join("scratchpad"))
        }
    }

    fn push_scratch_event(
        &mut self,
        sid: &str,
        preview_path: Option<String>,
        preview_content: Option<String>,
    ) {
        let Some(root) = self.session_scratch_root(sid) else {
            return;
        };
        let files = collect_scratch_entries(&root.join("work"));
        let input_files = collect_scratch_entries(&root.join("in"));
        let total_bytes = files.iter().map(|f| f.bytes).sum();
        self.pending_events
            .push(ChatEvent::ScratchUpdated(ScratchSnapshot {
                session_id: sid.to_owned(),
                files,
                input_files,
                total_bytes,
                preview_path,
                preview_content,
            }));
    }

    fn session_journal_dir(&self, sid: &str) -> PathBuf {
        self.session_dir(sid).join("journal")
    }

    fn push_journal_event(&mut self, sid: &str) {
        let dir = self.session_journal_dir(sid);
        let store = JournalStore::load(&dir);
        let journal_dir = dir.is_dir().then(|| dir.display().to_string());
        self.pending_events
            .push(ChatEvent::JournalUpdated(JournalSnapshot {
                session_id: sid.to_owned(),
                journal_dir,
                entries: store.entries,
            }));
    }

    fn push_mission_event(&mut self, sid: &str) {
        let dir = self.session_journal_dir(sid);
        let snap = MissionState::load(&dir)
            .map(|m| m.snapshot(sid))
            .unwrap_or_else(|| MissionSnapshot {
                session_id: sid.to_owned(),
                ..Default::default()
            });
        self.pending_events.push(ChatEvent::MissionUpdated(snap));
    }

    fn stop_active_mission_if_any(&mut self, sid: &str, note: &str) {
        let jdir = self.session_journal_dir(sid);
        if let Some(mut mission) = MissionState::load(&jdir)
            && matches!(
                mission.status,
                MissionStatus::Running | MissionStatus::Paused | MissionStatus::WaitingConfirmation
            )
        {
            mission.status = MissionStatus::Stopped;
            mission.last_note = Some(note.to_owned());
            let _ = mission.save(&jdir);
            self.push_mission_event(sid);
        }
    }

    fn push_history_event(&mut self, sid: &str) {
        let Some(meta) = self.sessions.iter().find(|s| s.id == sid).cloned() else {
            return;
        };
        let mut config_changed = false;
        if let Some(m) = meta.motion_mode {
            self.motion_mode = m;
            config_changed = true;
        }
        if let Some(a) = meta.spacewars_authority {
            self.spacewars_authority = a;
            config_changed = true;
        }
        if config_changed {
            self.push_config_event();
        }
        let turns = self.load_turns(&meta);
        let context = read_playtime_context_summary(
            &self.session_dir(sid),
            &meta.playtime_dir,
            meta.recover_from_playtime_dir.as_deref(),
            &turns,
        );
        self.pending_events.push(ChatEvent::HistoryLoaded {
            session_id: meta.id,
            turns,
            context,
            needs_recovery: meta.needs_recovery,
            active_turn: None,
        });
        self.push_notes_event(sid);
        self.push_scratch_event(sid, None, None);
        self.push_journal_event(sid);
        self.push_mission_event(sid);
    }

    fn seed_demo_session(&mut self) {
        let has_mode = matches!(self.config.preset, ChatPreset::Mouse | ChatPreset::Pmttm);
        let Ok(mut meta) = self.create_session(has_mode.then_some(MotionMode::ReadOnly)) else {
            return;
        };
        if self.config.preset == ChatPreset::Spacewars {
            meta.title = "Demo: overnight training + Clock check".into();
            let tid = new_unique_id("turn");
            let turn = ChatTurn {
                id: tid.clone(),
                prompt: "Check the training queue on framework, bump ship-v2 up a slot, and preview the duck event on the Clock.".into(),
                status: TurnStatus::Completed,
                started_at: now_rfc3339(),
                finished_at: Some(now_rfc3339()),
                thinking_text: "Reading training_queue_list and spacewars_clock_state first, then queueing Confirm & Run cards for both mutations.".into(),
                assistant_text: "## Training Queue (`framework.local:7878`)\n- Schedule: **TOP 4 · PRIORITY · 15m slice**\n- Running: `#14 smb-v1` (`nes-smb`), queued: `#18 contra-v1`, `#19 smb2-v1`, `#20 ship-v2`\n\n## Prepared Actions (awaiting confirmation)\n1. **Move training job #20 up by 1** (`Training: Confirm` is active)\n2. **Trigger Clock event `duck`** (`App: Read-only` is active)\n\nClick **Confirm & Run** on either card, or toggle **Training: Confirm** / **App: Read-only** in the header.".into(),
                tools: vec![
                    ToolTrace {
                        index: 1,
                        name: "training_queue_list".into(),
                        status: ToolStatus::Done,
                        summary: Some("4 jobs · priority · 4 slots".into()),
                        ..Default::default()
                    },
                    ToolTrace {
                        index: 2,
                        name: "training_queue_move".into(),
                        status: ToolStatus::Error,
                        summary: Some("Training: Confirm — queued for Confirm & Run".into()),
                        ..Default::default()
                    },
                    ToolTrace {
                        index: 3,
                        name: "spacewars_clock_trigger".into(),
                        status: ToolStatus::Error,
                        summary: Some("App: Read-only — queued for Confirm & Run".into()),
                        ..Default::default()
                    },
                ],
                images: Vec::new(),
                proposals: vec![
                    ProposalCard {
                        id: "demo-sw-train-1".into(),
                        action: "spacewars_training".into(),
                        label: "Move training job #20 up by 1".into(),
                        rationale: "Training mutations require confirmation (toggle Training: Confirm -> Auto in header to run directly).".into(),
                        fields: vec![
                            ("Tool".into(), "training_queue_move".into()),
                            ("Command".into(), "engine-agent queue move --remote framework.local:7878 --steps 1 20 up".into()),
                        ],
                        effects: vec!["Runs engine-agent against the configured training remote".into()],
                        detail: None,
                        status: ProposalStatus::Pending,
                        progress_phase: None,
                        error: None,
                        can_refresh: false,
                        payload: json!({
                            "category": "training_mutation",
                            "cli_program": "engine-agent",
                            "cli_args": ["queue", "move", "--steps", "1", "20", "up"],
                            "display_command": "engine-agent queue move --remote framework.local:7878 --steps 1 20 up",
                        }),
                    },
                    ProposalCard {
                        id: "demo-sw-app-2".into(),
                        action: "spacewars_app".into(),
                        label: "Trigger Clock event `duck`".into(),
                        rationale: "Live app control is Read-only (toggle App: Read-only -> Armed in header to run directly).".into(),
                        fields: vec![
                            ("Tool".into(), "spacewars_clock_trigger".into()),
                            ("Command".into(), "spacewars-cli clock trigger --json duck".into()),
                        ],
                        effects: vec!["Sends spacewars-cli command to the live Space Wars control socket".into()],
                        detail: None,
                        status: ProposalStatus::Pending,
                        progress_phase: None,
                        error: None,
                        can_refresh: false,
                        payload: json!({
                            "category": "app_control",
                            "cli_program": "spacewars-cli",
                            "cli_args": ["clock", "trigger", "--json", "duck"],
                            "display_command": "spacewars-cli clock trigger --json duck",
                        }),
                    },
                ],
                stop_reason: Some("agent_finished".into()),
                error: None,
                needs_recovery: false,
                usage: Some(TurnUsage {
                    context_input_tokens: Some(9_800),
                    context_tokens: Some(262_144),
                    generated_tokens: Some(420),
                    model_calls: Some(2),
                    elapsed_ms: Some(3_200),
                    compacted: false,
                }),
                telemetry: None,
            };
            meta.turns.push(tid.clone());
            let _ = write_atomic_private(
                &self.turn_path(&meta.id, &tid),
                &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
            );
            let _ = write_atomic_private(
                &self.meta_path(&meta.id),
                &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
            );
            if let Some(slot) = self.sessions.iter_mut().find(|s| s.id == meta.id) {
                *slot = meta;
            }
            return;
        }
        if self.config.preset == ChatPreset::Pmttm {
            meta.title = "Demo: bed check & print prep".into();
            let tid = new_unique_id("turn");
            let turn = ChatTurn {
                id: tid.clone(),
                prompt: "Check the CORE One+ status and camera, then prepare to print the Mouse sensor mount.".into(),
                status: TurnStatus::Completed,
                started_at: now_rfc3339(),
                finished_at: Some(now_rfc3339()),
                thinking_text: "Checking printer status via get_status and inspecting the smooth PEI sheet via look before preparing a start_print card.".into(),
                assistant_text: "## CORE One+ Status\n- State: **IDLE** (nozzle `26.5 °C`, bed `24.8 °C`, USB available)\n- Smooth PEI sheet looks clear in the Buddy3D camera view\n\n### Ready to print\nI prepared — but did not start — a **Start print** action card for `SPATUL~1.BGC` (`bed_clear: true`).\n\nClick **Confirm & Run** to start, or toggle **Read-only → Armed** in the header.".into(),
                tools: vec![
                    ToolTrace {
                        index: 1,
                        name: "get_status".into(),
                        status: ToolStatus::Done,
                        summary: Some("IDLE · nozzle 26.5 C · bed 24.8 C".into()),
                        ..Default::default()
                    },
                    ToolTrace {
                        index: 2,
                        name: "look".into(),
                        status: ToolStatus::Done,
                        summary: Some("1280x720 JPEG · Buddy3D camera".into()),
                        ..Default::default()
                    },
                    ToolTrace {
                        index: 3,
                        name: "start_print".into(),
                        status: ToolStatus::Error,
                        summary: Some("print_control_disabled — queued for operator confirmation".into()),
                        ..Default::default()
                    },
                ],
                images: Vec::new(),
                proposals: vec![ProposalCard {
                    id: "demo-pmttm-1".into(),
                    action: "pmttm_start_print".into(),
                    label: "Start print: SPATUL~1.BGC".into(),
                    rationale: "Build plate verified clear; ready to launch print via pmttmd.".into(),
                    fields: vec![
                        ("File".into(), "SPATUL~1.BGC".into()),
                        ("Bed clear".into(), "confirmed".into()),
                    ],
                    effects: vec![
                        "Arms pmttmd safety and sends POST /api/v1/print/start".into(),
                        "pmttmd automatically records telemetry, layer frames, and timelapse.mp4".into(),
                    ],
                    detail: None,
                    status: ProposalStatus::Pending,
                    progress_phase: None,
                    error: None,
                    can_refresh: false,
                    payload: json!({"action": "start_print", "path": "SPATUL~1.BGC", "bed_clear": true}),
                }],
                stop_reason: Some("agent_finished".into()),
                error: None,
                needs_recovery: false,
                usage: Some(TurnUsage {
                    context_input_tokens: Some(8_400),
                    context_tokens: Some(131_072),
                    generated_tokens: Some(420),
                    model_calls: Some(3),
                    elapsed_ms: Some(4_200),
                    compacted: false,
                }),
                telemetry: None,
            };
            meta.turns.push(tid.clone());
            let _ = write_atomic_private(
                &self.turn_path(&meta.id, &tid),
                &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
            );
            let _ = write_atomic_private(
                &self.meta_path(&meta.id),
                &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
            );
            if let Some(slot) = self.sessions.iter_mut().find(|s| s.id == meta.id) {
                *slot = meta;
            }
            return;
        }
        meta.title = "Demo: center-obstacle survey".into();
        let tid = new_unique_id("turn");
        let turn = ChatTurn {
            id: tid.clone(),
            prompt: "Check vitals, look ahead, and propose a cautious 20s cruise around the center obstacle.".into(),
            status: TurnStatus::Completed,
            started_at: now_rfc3339(),
            finished_at: Some(now_rfc3339()),
            thinking_text: "Checking battery/tether via get_vitals, capturing forward frame via look, then proposing a bounded cruise.".into(),
            assistant_text: "## Rover Status\n- Battery **11.85 V** (`discharging`, unplugged)\n- Forward clearance `0.78 m` — center obstacle visible ahead\n\n### Recommended next step\nI prepared — but did not execute — a **Drive around (cruise)** action card:\n- Mode: `cruise` for `20 s` at `0.14 m/s`\n- Reflex soft-wall and hard-stop protections stay active on `moused`\n\nClick **Confirm & Run** to execute, or flip **Read-only** in the header to arm bounded motion.".into(),
            tools: vec![
                ToolTrace {
                    index: 1,
                    name: "get_vitals".into(),
                    status: ToolStatus::Done,
                    summary: Some("11.85 V · unplugged · clr 0.78 m".into()),
                    detail: Some("{\n  \"battery_v\": 11.85,\n  \"tether_state\": \"disconnected\",\n  \"forward_clearance_m\": 0.78\n}".into()),
                    ..Default::default()
                },
                ToolTrace {
                    index: 2,
                    name: "look".into(),
                    status: ToolStatus::Done,
                    summary: Some("640x480 JPEG · Fixed front camera".into()),
                    ..Default::default()
                },
                ToolTrace {
                    index: 3,
                    name: "drive_around".into(),
                    status: ToolStatus::Error,
                    summary: Some("motion_disabled — queued for operator confirmation".into()),
                    detail: Some("{\n  \"mode\": \"cruise\",\n  \"duration_s\": 20.0,\n  \"speed_mps\": 0.14\n}".into()),
                    ..Default::default()
                },
            ],
            images: Vec::new(),
            proposals: vec![ProposalCard {
                id: "demo-prop-1".into(),
                action: "drive_around".into(),
                label: "Drive around (cruise)".into(),
                rationale: "Autonomous loop around center obstacle while keeping Reflex active.".into(),
                fields: vec![
                    ("Mode".into(), "cruise".into()),
                    ("Duration".into(), "20 s".into()),
                    ("Speed".into(), "0.14 m/s".into()),
                ],
                effects: vec![
                    "Sends POST /roam to live moused".into(),
                    "Press STOP Rover at any time to halt immediately".into(),
                ],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"mode": "cruise", "duration_s": 20.0, "speed_mps": 0.14}),
            }],
            stop_reason: Some("agent_finished".into()),
            error: None,
            needs_recovery: false,
            usage: Some(TurnUsage {
                context_input_tokens: Some(14_200),
                context_tokens: Some(262_144),
                generated_tokens: Some(1_180),
                model_calls: Some(3),
                elapsed_ms: Some(9_400),
                compacted: false,
            }),
            telemetry: None,
        };
        meta.turns.push(tid.clone());
        let _ = write_atomic_private(
            &self.turn_path(&meta.id, &tid),
            &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
        );
        let _ = write_atomic_private(
            &self.meta_path(&meta.id),
            &serde_json::to_vec_pretty(&meta).unwrap_or_default(),
        );
        if let Some(slot) = self.sessions.iter_mut().find(|s| s.id == meta.id) {
            *slot = meta;
        }
    }

    fn start_turn(&mut self, ctx: &egui::Context, session_id: Option<String>, prompt: String) {
        if self.active_turn.is_some() {
            return;
        }
        let Some(resolved) = self.resolved.clone() else {
            self.pending_events.push(ChatEvent::Error(Some(
                "Inference endpoint is not ready yet.".into(),
            )));
            return;
        };

        let meta =
            match session_id.and_then(|sid| self.sessions.iter().find(|s| s.id == sid).cloned()) {
                Some(m) => m,
                None => {
                    let mode = matches!(self.config.preset, ChatPreset::Mouse | ChatPreset::Pmttm)
                        .then_some(self.motion_mode);
                    match self.create_session(mode) {
                        Ok(m) => m,
                        Err(err) => {
                            self.pending_events.push(ChatEvent::Error(Some(format!(
                                "create session failed: {err}"
                            ))));
                            return;
                        }
                    }
                }
            };

        let sid = meta.id.clone();
        if self.has_unresolved_child(&sid) {
            self.pending_events.push(ChatEvent::Error(Some(
                "Previous turn subprocess for this session is still exiting; wait for cleanup before starting another turn.".into(),
            )));
            return;
        }
        let session_fence = self.session_fence(&sid);
        let tid = new_unique_id("turn");
        let mut updated_meta = meta.clone();
        if updated_meta.turns.is_empty() {
            updated_meta.title = derive_session_title(&prompt);
        }
        if matches!(self.config.preset, ChatPreset::Mouse | ChatPreset::Pmttm) {
            updated_meta.motion_mode = Some(self.motion_mode);
        }
        if self.config.preset == ChatPreset::Spacewars {
            updated_meta.spacewars_authority = Some(self.spacewars_authority);
        }
        updated_meta.turns.push(tid.clone());
        updated_meta.updated_at = now_rfc3339();
        let _ = write_atomic_private(
            &self.meta_path(&sid),
            &serde_json::to_vec_pretty(&updated_meta).unwrap_or_default(),
        );
        if let Some(slot) = self.sessions.iter_mut().find(|s| s.id == sid) {
            *slot = updated_meta.clone();
        }
        self.selected_session = Some(sid.clone());
        self.push_sessions_event();

        let initial_turn = ChatTurn {
            id: tid.clone(),
            prompt: prompt.clone(),
            status: TurnStatus::Running,
            started_at: now_rfc3339(),
            ..Default::default()
        };
        let _ = write_atomic_private(
            &self.turn_path(&sid, &tid),
            &serde_json::to_vec_pretty(&initial_turn).unwrap_or_default(),
        );
        self.pending_events.push(ChatEvent::TurnUpdated {
            session_id: sid.clone(),
            turn: initial_turn.clone(),
            live_status: Some("Starting turn…".into()),
            context: None,
        });

        let cancel = Arc::new(AtomicBool::new(false));
        self.active_turn = Some(ActiveTurnHandle {
            cancel: Arc::clone(&cancel),
        });

        let (wire_prompt, new_memory_sig, memory_path) =
            if let Some(mem_path) = self.durable_memory_path() {
                let store = DurableMemoryStore::load(&mem_path);
                let (wire, sig) = compose_prompt_with_memory(
                    &prompt,
                    &store,
                    updated_meta.last_injected_memory_sig.as_deref(),
                );
                (wire, Some(sig), Some(mem_path))
            } else {
                (prompt.clone(), None, None)
            };

        if matches!(self.config.endpoint_source, EndpointSource::Demo) {
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            let turn_path = self.turn_path(&sid, &tid);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(250));
                let mut done = initial_turn;
                done.status = TurnStatus::Completed;
                done.finished_at = Some(now_rfc3339());
                done.assistant_text = format!(
                    "*(Demo offline mode)* Received prompt:\n\n> {}\n\nLaunch with `--profile <name>` or `--endpoint <url> --model-lock <lock>` to connect to a live Playtime model.",
                    done.prompt
                );
                done.stop_reason = Some("agent_finished".into());
                done.usage = Some(TurnUsage {
                    context_input_tokens: Some(15_100),
                    context_tokens: Some(262_144),
                    generated_tokens: Some(42),
                    model_calls: Some(1),
                    elapsed_ms: Some(250),
                    compacted: false,
                });
                let _ = write_atomic_private(
                    &turn_path,
                    &serde_json::to_vec_pretty(&done).unwrap_or_default(),
                );
                let _ = tx.send(WorkerMsg::TurnDone {
                    session_id: sid,
                    turn: done,
                    context: Some(ChatContextSummary {
                        context_tokens: Some(262_144),
                        used_tokens: Some(15_100),
                        percent: Some(5),
                        trigger_percent: 75,
                        trigger_tokens: None,
                        compactions: 0,
                    }),
                    forked_ready: false,
                    injected_memory_sig: new_memory_sig,
                });
                ctx.request_repaint();
            });
            return;
        }

        let cfg = self.config.clone();
        let session_dir = self.session_dir(&sid);
        let turn_path = self.turn_path(&sid, &tid);
        let motion_mode = self.motion_mode;
        let spacewars_authority = self.spacewars_authority;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            run_playtime_chat_turn(
                cfg,
                resolved,
                sid,
                updated_meta,
                motion_mode,
                spacewars_authority,
                session_dir,
                turn_path,
                initial_turn,
                wire_prompt,
                memory_path,
                new_memory_sig,
                cancel,
                session_fence,
                tx,
                ctx,
            );
        });
    }

    fn recover_session(&mut self, sid: &str) {
        if self.has_unresolved_child(sid) {
            self.pending_events.push(ChatEvent::Error(Some(
                "Cannot recover session while a previous subprocess is still exiting.".into(),
            )));
            return;
        }
        let sdir = self.session_dir(sid);
        let Some(meta) = self.sessions.iter_mut().find(|s| s.id == sid) else {
            return;
        };
        let prev_dir = meta.playtime_dir.clone();
        let prev_has_head = sdir.join(&prev_dir).join("head.json").is_file();
        meta.recovery_generation += 1;
        meta.playtime_dir = format!("playtime-r{}", meta.recovery_generation);
        meta.recover_from_playtime_dir = prev_has_head.then_some(prev_dir);
        meta.needs_recovery = false;
        meta.updated_at = now_rfc3339();
        let snapshot = meta.clone();
        let _ = write_atomic_private(
            &self.meta_path(sid),
            &serde_json::to_vec_pretty(&snapshot).unwrap_or_default(),
        );
        self.push_sessions_event();
        self.push_history_event(sid);
    }

    fn handle_proposal_confirm(
        &mut self,
        ctx: &egui::Context,
        session_id: String,
        turn_id: String,
        card_id: String,
    ) {
        // B4: Refuse to launch confirmed commands on a session with an
        // unresolved child subprocess.
        if self.has_unresolved_child(&session_id) {
            self.pending_events.push(ChatEvent::Error(Some(
                "Cannot execute confirmed command while a previous subprocess for this session is still exiting.".into(),
            )));
            return;
        }
        let turn_path = self.turn_path(&session_id, &turn_id);
        let Ok(bytes) = fs::read(&turn_path) else {
            return;
        };
        let Ok(mut turn) = serde_json::from_slice::<ChatTurn>(&bytes) else {
            return;
        };
        let Some(card) = turn.proposals.iter_mut().find(|c| c.id == card_id) else {
            return;
        };
        if card.status != ProposalStatus::Pending {
            return;
        }
        if matches!(card.action.as_str(), "memory_remember" | "memory_forget") {
            let Some(mem_path) = self.durable_memory_path() else {
                card.status = ProposalStatus::Failed;
                card.error = Some("Durable memory is not configured for this preset.".into());
                let updated = card.clone();
                let _ = write_atomic_private(
                    &turn_path,
                    &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
                );
                self.pending_events.push(ChatEvent::ProposalUpdated {
                    session_id,
                    turn_id,
                    card: updated,
                });
                return;
            };
            let mut store = DurableMemoryStore::load(&mem_path);
            let res: Result<String, String> = if card.action == "memory_remember" {
                let key = card.payload["key"].as_str().unwrap_or("");
                let topic = card.payload["topic"].as_str().unwrap_or("lesson");
                let summary = card.payload["summary"].as_str().unwrap_or("");
                let pinned = card.payload["pinned"].as_bool().unwrap_or(false);
                store
                    .upsert(key, topic, summary, pinned, &now_rfc3339())
                    .and_then(|updated| {
                        store
                            .save(&mem_path)
                            .map_err(|e| format!("Failed to save durable memory: {e}"))
                            .map(|()| {
                                if updated {
                                    format!("Updated '{key}' in durable memory")
                                } else {
                                    format!("Saved '{key}' to durable memory")
                                }
                            })
                    })
            } else {
                let key = card.payload["key"].as_str().unwrap_or("");
                let removed = store.forget(key);
                store
                    .save(&mem_path)
                    .map_err(|e| format!("Failed to update durable memory: {e}"))
                    .map(|()| {
                        if removed {
                            format!("Removed '{key}' from durable memory")
                        } else {
                            format!("'{key}' was already absent from durable memory")
                        }
                    })
            };
            match res {
                Ok(phase) => {
                    card.status = ProposalStatus::Completed;
                    card.progress_phase = Some(phase);
                    card.error = None;
                }
                Err(err) => {
                    card.status = ProposalStatus::Failed;
                    card.progress_phase = None;
                    card.error = Some(err);
                }
            }
            let updated = card.clone();
            let _ = write_atomic_private(
                &turn_path,
                &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
            );
            self.pending_events.push(ChatEvent::ProposalUpdated {
                session_id,
                turn_id,
                card: updated,
            });
            self.push_memory_event();
            return;
        }
        if card.action == "power_off" {
            self.stop_active_mission_if_any(&session_id, "Powering off rover");
        }
        card.status = ProposalStatus::Running;
        card.progress_phase = Some("Executing confirmed command…".into());
        let running_card = card.clone();
        let _ = write_atomic_private(
            &turn_path,
            &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
        );
        self.pending_events.push(ChatEvent::ProposalUpdated {
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            card: running_card.clone(),
        });

        let mouse_url = self.config.mouse.url.clone();
        let spacewars_cfg = self.config.spacewars.clone();
        let playtime_chat_bin = self.config.playtime_chat_bin.clone();
        let session_fence = self.session_fence(&session_id);
        let pmttm_url = (self.config.preset == ChatPreset::Pmttm).then(|| self.config.pmttm_url());
        let demo = matches!(self.config.endpoint_source, EndpointSource::Demo);
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut finished = running_card;
            if demo {
                thread::sleep(Duration::from_millis(350));
                finished.status = ProposalStatus::Completed;
                finished.progress_phase = Some("Demo confirmed (no live target connected)".into());
            } else if matches!(
                finished.action.as_str(),
                "spacewars_app" | "spacewars_training"
            ) {
                if spacewars_cfg.sim {
                    let preview = finished.payload["display_command"]
                        .as_str()
                        .unwrap_or(&finished.label);
                    finished.status = ProposalStatus::Completed;
                    finished.progress_phase = Some(format!("Confirmed in sim: {preview}"));
                    finished.error = None;
                } else {
                    match execute_spacewars_proposal(
                        &playtime_chat_bin,
                        &spacewars_cfg,
                        &finished,
                        &session_fence,
                    ) {
                        Ok(summary) => {
                            finished.status = ProposalStatus::Completed;
                            finished.progress_phase = Some(summary);
                            finished.error = None;
                        }
                        Err(err) => {
                            finished.status = ProposalStatus::Failed;
                            finished.progress_phase = None;
                            finished.error = Some(err);
                        }
                    }
                }
            } else if let Some(base_url) = pmttm_url {
                match execute_pmttm_proposal(&base_url, &finished) {
                    Ok(summary) => {
                        finished.status = ProposalStatus::Completed;
                        finished.progress_phase = Some(summary);
                        finished.error = None;
                    }
                    Err(err) => {
                        finished.status = ProposalStatus::Failed;
                        finished.progress_phase = None;
                        finished.error = Some(err);
                    }
                }
            } else if let Some(base_url) = mouse_url {
                match execute_mouse_proposal(&base_url, &finished) {
                    Ok(summary) => {
                        finished.status = ProposalStatus::Completed;
                        finished.progress_phase = Some(summary);
                        finished.error = None;
                    }
                    Err(err) => {
                        finished.status = ProposalStatus::Failed;
                        finished.progress_phase = None;
                        finished.error = Some(err);
                    }
                }
            } else {
                finished.status = ProposalStatus::Blocked;
                finished.progress_phase = None;
                finished.error = Some("Confirm & Run requires a live target.".into());
            }
            if let Ok(raw) = fs::read(&turn_path)
                && let Ok(mut disk_turn) = serde_json::from_slice::<ChatTurn>(&raw)
                && let Some(slot) = disk_turn.proposals.iter_mut().find(|c| c.id == finished.id)
            {
                *slot = finished.clone();
                let _ = write_atomic_private(
                    &turn_path,
                    &serde_json::to_vec_pretty(&disk_turn).unwrap_or_default(),
                );
            }
            let _ = tx.send(WorkerMsg::ProposalStatus {
                session_id,
                turn_id,
                card: finished,
            });
            ctx.request_repaint();
        });
    }

    fn handle_proposal_discard(&mut self, session_id: &str, turn_id: &str, card_id: &str) {
        let turn_path = self.turn_path(session_id, turn_id);
        let Ok(bytes) = fs::read(&turn_path) else {
            return;
        };
        let Ok(mut turn) = serde_json::from_slice::<ChatTurn>(&bytes) else {
            return;
        };
        let Some(card) = turn.proposals.iter_mut().find(|c| c.id == card_id) else {
            return;
        };
        card.status = ProposalStatus::Discarded;
        card.progress_phase = None;
        let updated = card.clone();
        let _ = write_atomic_private(
            &turn_path,
            &serde_json::to_vec_pretty(&turn).unwrap_or_default(),
        );
        self.pending_events.push(ChatEvent::ProposalUpdated {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            card: updated,
        });
    }

    fn trigger_emergency_stop(&mut self, ctx: &egui::Context) {
        if self.config.preset == ChatPreset::Pmttm {
            let base_url = self.config.pmttm_url();
            self.pending_events.push(ChatEvent::StatusBanner(Some(
                "Sending POST /api/v1/job/stop…".into(),
            )));
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let res =
                    http_post_json(&base_url, "/api/v1/job/stop", None, Duration::from_secs(5))
                        .map(|(code, _)| format!("Print stopped (HTTP {code})"));
                let _ = tx.send(WorkerMsg::EmergencyStopResult(res));
                ctx.request_repaint();
            });
            return;
        }
        let Some(base_url) = self.config.mouse.url.clone() else {
            return;
        };
        self.pending_events
            .push(ChatEvent::StatusBanner(Some("Sending POST /stop…".into())));
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = http_post_json(&base_url, "/stop", None, Duration::from_secs(2))
                .map(|(code, _)| format!("Rover stopped (HTTP {code})"));
            let _ = tx.send(WorkerMsg::EmergencyStopResult(res));
            ctx.request_repaint();
        });
    }

    fn trigger_confirm_unplugged(&mut self, ctx: &egui::Context) {
        let Some(base_url) = self.config.mouse.url.clone() else {
            return;
        };
        self.pending_events.push(ChatEvent::StatusBanner(Some(
            "Confirming tether unplugged…".into(),
        )));
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let payload = json!({"state": "disconnected"});
            let (result, confirmed) = match http_post_json(
                &base_url,
                "/tether",
                Some(&payload),
                Duration::from_secs(3),
            ) {
                Ok((code, body)) if (200..300).contains(&code) => {
                    let state = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["tether_state"].as_str().map(str::to_owned));
                    let ok_unplugged = state.as_deref().is_none_or(|s| s == "disconnected");
                    if ok_unplugged {
                        (
                            Ok("Tether confirmed unplugged — ready to drive".into()),
                            true,
                        )
                    } else {
                        (
                            Err(format!(
                                "rover still reports tether '{}'",
                                state.unwrap_or_default()
                            )),
                            false,
                        )
                    }
                }
                Ok((code, body)) => {
                    let detail = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| format!("HTTP {code}"));
                    (Err(detail), false)
                }
                Err(err) => (Err(err), false),
            };
            let _ = tx.send(WorkerMsg::ConfirmUnpluggedResult { result, confirmed });
            ctx.request_repaint();
        });
    }

    fn trigger_clear_pins(&mut self, ctx: &egui::Context) {
        let Some(base_url) = self.config.mouse.url.clone() else {
            return;
        };
        self.pending_events.push(ChatEvent::StatusBanner(Some(
            "Clearing rover landmark pins…".into(),
        )));
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = match http_delete_json(&base_url, "/landmarks?all=1", Duration::from_secs(3))
            {
                Ok((code, body)) if (200..300).contains(&code) => {
                    let removed = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["removed"].as_u64());
                    match removed {
                        Some(0) => Ok("No rover landmark pins to clear".into()),
                        Some(n) => Ok(format!("Cleared {n} rover landmark pin(s)")),
                        None => Ok(format!("Cleared rover landmark pins (HTTP {code})")),
                    }
                }
                Ok((code, body)) => {
                    let detail = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| format!("HTTP {code}"));
                    Err(detail)
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(WorkerMsg::ClearPinsResult(res));
            ctx.request_repaint();
        });
    }

    fn trigger_power_off(&mut self, ctx: &egui::Context) {
        let Some(base_url) = self.config.mouse.url.clone() else {
            return;
        };
        self.pending_events.push(ChatEvent::StatusBanner(Some(
            "Requesting clean Pi poweroff…".into(),
        )));
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let body = json!({
                "confirm": true,
                "reason": "operator_chat_ui",
            });
            let res = match http_post_json(
                &base_url,
                "/shutdown",
                Some(&body),
                Duration::from_secs(5),
            ) {
                Ok((code, resp)) if (200..300).contains(&code) => {
                    let msg = serde_json::from_str::<Value>(&resp)
                            .ok()
                            .and_then(|v| v["message"].as_str().map(str::to_owned))
                            .unwrap_or_else(|| {
                                "Pi shutting down — wait ~10s (solid red LED) before flipping the main switch."
                                    .into()
                            });
                    Ok(msg)
                }
                Ok((code, resp)) => {
                    let detail = serde_json::from_str::<Value>(&resp)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| format!("HTTP {code}"));
                    Err(detail)
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(WorkerMsg::PowerOffResult(res));
            ctx.request_repaint();
        });
    }
}

impl Drop for PlaytimeRunner {
    fn drop(&mut self) {
        if let Some(turn) = &self.active_turn {
            turn.cancel.store(true, Ordering::Release);
        }
        if let Some(mut hold) = self.hold.take() {
            hold.release();
        }
    }
}

impl ChatBackend for PlaytimeRunner {
    fn poll(&mut self, ctx: &egui::Context) -> Vec<ChatEvent> {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::HoldReady { resolved, hold } => {
                    self.resolved = Some(resolved);
                    self.hold = Some(hold);
                    self.hold_banner = None;
                    self.pending_events.push(ChatEvent::StatusBanner(None));
                    self.pending_events.push(ChatEvent::Error(None));
                    self.push_config_event();
                }
                WorkerMsg::HoldStatus(status) => {
                    self.hold_banner = Some(status.clone());
                    self.pending_events
                        .push(ChatEvent::StatusBanner(Some(status)));
                }
                WorkerMsg::HoldFailed(err) => {
                    self.hold_banner = None;
                    self.pending_events.push(ChatEvent::StatusBanner(None));
                    self.pending_events.push(ChatEvent::Error(Some(err)));
                    self.push_config_event();
                }
                WorkerMsg::TurnEvent(ev) => {
                    self.pending_events.push(ev);
                }
                WorkerMsg::TurnDone {
                    session_id,
                    mut turn,
                    context,
                    forked_ready,
                    injected_memory_sig,
                } => {
                    self.active_turn = None;
                    if let Some(meta) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                        if forked_ready {
                            meta.recover_from_playtime_dir = None;
                        } else if let Some(prev_dir) = meta.recover_from_playtime_dir.take() {
                            meta.playtime_dir = prev_dir;
                            meta.recovery_generation = meta.recovery_generation.saturating_sub(1);
                            meta.needs_recovery = true;
                            turn.needs_recovery = true;
                        }
                        if turn.needs_recovery {
                            meta.needs_recovery = true;
                        }
                        if turn.status == TurnStatus::Completed
                            && let Some(sig) = injected_memory_sig
                        {
                            meta.last_injected_memory_sig = Some(sig);
                        }
                        meta.updated_at = now_rfc3339();
                        let snapshot = meta.clone();
                        let _ = write_atomic_private(
                            &self.meta_path(&session_id),
                            &serde_json::to_vec_pretty(&snapshot).unwrap_or_default(),
                        );
                    }
                    let finished_turn = turn.clone();
                    self.push_sessions_event();
                    self.pending_events.push(ChatEvent::TurnFinished {
                        session_id: session_id.clone(),
                        turn,
                        context,
                    });
                    self.push_notes_event(&session_id);
                    self.push_scratch_event(&session_id, None, None);

                    // Advance active autonomous mission cleanly between bounded phase turns.
                    let jdir = self.session_journal_dir(&session_id);
                    if let Some(mut mission) = MissionState::load(&jdir)
                        && mission.status == MissionStatus::Running
                    {
                        let scratch_work = self
                            .session_scratch_root(&session_id)
                            .map(|r| r.join("work"));
                        let mut journal = JournalStore::load(&jdir);
                        let decision = mission.advance_after_turn(
                            &finished_turn,
                            self.motion_mode,
                            &jdir,
                            scratch_work.as_deref(),
                            &mut journal,
                        );
                        self.push_journal_event(&session_id);
                        self.push_mission_event(&session_id);
                        if let StepDecision::ContinueWithPrompt(next_prompt) = decision {
                            self.start_turn(ctx, Some(session_id.clone()), next_prompt);
                        }
                    }
                }
                WorkerMsg::ProposalStatus {
                    session_id,
                    turn_id,
                    card,
                } => {
                    let completed = card.status == ProposalStatus::Completed;
                    self.pending_events.push(ChatEvent::ProposalUpdated {
                        session_id: session_id.clone(),
                        turn_id,
                        card,
                    });
                    if completed {
                        let jdir = self.session_journal_dir(&session_id);
                        if let Some(mut mission) = MissionState::load(&jdir)
                            && mission.status == MissionStatus::WaitingConfirmation
                        {
                            mission.last_note = Some(
                                "Confirmed move ran — click Resume to continue behavior".into(),
                            );
                            let _ = mission.save(&jdir);
                            self.push_mission_event(&session_id);
                        }
                    }
                }
                WorkerMsg::EmergencyStopResult(res) => match res {
                    Ok(msg) => {
                        self.pending_events
                            .push(ChatEvent::StatusBanner(self.hold_banner.clone()));
                        self.pending_events.push(ChatEvent::Error(None));
                        self.pending_events.push(ChatEvent::StatusBanner(Some(msg)));
                    }
                    Err(err) => {
                        self.pending_events
                            .push(ChatEvent::StatusBanner(self.hold_banner.clone()));
                        self.pending_events
                            .push(ChatEvent::Error(Some(format!("POST /stop failed: {err}"))));
                    }
                },
                WorkerMsg::ConfirmUnpluggedResult { result, confirmed } => match result {
                    Ok(msg) => {
                        if confirmed {
                            self.pending_events
                                .push(ChatEvent::RoverTetherState(Some("disconnected".into())));
                            if let Some(sid) = self.selected_session.clone() {
                                let jdir = self.session_journal_dir(&sid);
                                if let Some(mut mission) = MissionState::load(&jdir)
                                    && mission.status == MissionStatus::Paused
                                {
                                    mission.last_tether_state = Some("disconnected".into());
                                    mission.last_motion_armed = None;
                                    if mission.last_note.as_deref().is_some_and(|n| {
                                        n.contains("Confirm Unplugged") || n.contains("tether")
                                    }) {
                                        mission.last_note = Some(
                                            "Tether confirmed unplugged — click Resume".into(),
                                        );
                                    }
                                    let _ = mission.save(&jdir);
                                    self.push_mission_event(&sid);
                                }
                            }
                        }
                        self.pending_events.push(ChatEvent::Error(None));
                        self.pending_events.push(ChatEvent::StatusBanner(Some(msg)));
                    }
                    Err(err) => {
                        self.pending_events
                            .push(ChatEvent::StatusBanner(self.hold_banner.clone()));
                        self.pending_events.push(ChatEvent::Error(Some(format!(
                            "Confirm Unplugged failed: {err}"
                        ))));
                    }
                },
                WorkerMsg::ClearPinsResult(res) => match res {
                    Ok(msg) => {
                        self.pending_events.push(ChatEvent::Error(None));
                        self.pending_events.push(ChatEvent::StatusBanner(Some(msg)));
                    }
                    Err(err) => {
                        self.pending_events
                            .push(ChatEvent::StatusBanner(self.hold_banner.clone()));
                        self.pending_events
                            .push(ChatEvent::Error(Some(format!("Clear Pins failed: {err}"))));
                    }
                },
                WorkerMsg::PowerOffResult(res) => match res {
                    Ok(msg) => {
                        self.pending_events.push(ChatEvent::Error(None));
                        self.pending_events.push(ChatEvent::StatusBanner(Some(msg)));
                    }
                    Err(err) => {
                        self.pending_events
                            .push(ChatEvent::StatusBanner(self.hold_banner.clone()));
                        self.pending_events
                            .push(ChatEvent::Error(Some(format!("Power Off failed: {err}"))));
                    }
                },
            }
        }
        std::mem::take(&mut self.pending_events)
    }

    fn dispatch(&mut self, ctx: &egui::Context, command: ChatCommand) {
        match command {
            ChatCommand::NewSession => {
                if self.active_turn.is_some() {
                    return;
                }
                let mode = matches!(self.config.preset, ChatPreset::Mouse | ChatPreset::Pmttm)
                    .then_some(self.motion_mode);
                match self.create_session(mode) {
                    Ok(meta) => {
                        let sid = meta.id;
                        self.push_sessions_event();
                        self.push_history_event(&sid);
                    }
                    Err(err) => {
                        self.pending_events
                            .push(ChatEvent::Error(Some(format!("new session failed: {err}"))));
                    }
                }
            }
            ChatCommand::SelectSession(sid) => {
                if self.active_turn.is_some() {
                    return;
                }
                self.selected_session = Some(sid.clone());
                self.push_sessions_event();
                self.push_history_event(&sid);
            }
            ChatCommand::SendPrompt { session_id, prompt } => {
                self.start_turn(ctx, session_id, prompt);
            }
            ChatCommand::StopTurn { session_id, .. } => {
                if let Some(turn) = &self.active_turn {
                    turn.cancel.store(true, Ordering::Release);
                }
                self.stop_active_mission_if_any(&session_id, "Stopped by operator");
            }
            ChatCommand::RecoverSession { session_id } => {
                if self.active_turn.is_none() {
                    self.recover_session(&session_id);
                }
            }
            ChatCommand::SetMotionMode(next_mode) => {
                if self.active_turn.is_some()
                    || !matches!(self.config.preset, ChatPreset::Mouse | ChatPreset::Pmttm)
                {
                    return;
                }
                self.motion_mode = next_mode;
                if let Some(sid) = self.selected_session.clone()
                    && let Some(meta) = self.sessions.iter_mut().find(|s| s.id == sid)
                {
                    meta.motion_mode = Some(next_mode);
                    meta.updated_at = now_rfc3339();
                    let bytes = serde_json::to_vec_pretty(meta).unwrap_or_default();
                    let path = self.meta_path(&sid);
                    let _ = write_atomic_private(&path, &bytes);
                }
                self.push_config_event();
                self.push_sessions_event();
            }
            ChatCommand::SetSpacewarsAppControl(enabled) => {
                if self.active_turn.is_some() || self.config.preset != ChatPreset::Spacewars {
                    return;
                }
                self.spacewars_authority.app_control = enabled;
                if let Some(sid) = self.selected_session.clone()
                    && let Some(meta) = self.sessions.iter_mut().find(|s| s.id == sid)
                {
                    meta.spacewars_authority = Some(self.spacewars_authority);
                    meta.updated_at = now_rfc3339();
                    let bytes = serde_json::to_vec_pretty(meta).unwrap_or_default();
                    let path = self.meta_path(&sid);
                    let _ = write_atomic_private(&path, &bytes);
                }
                self.push_config_event();
                self.push_sessions_event();
            }
            ChatCommand::SetSpacewarsTrainingMutations(enabled) => {
                if self.active_turn.is_some() || self.config.preset != ChatPreset::Spacewars {
                    return;
                }
                self.spacewars_authority.training_mutations = enabled;
                if let Some(sid) = self.selected_session.clone()
                    && let Some(meta) = self.sessions.iter_mut().find(|s| s.id == sid)
                {
                    meta.spacewars_authority = Some(self.spacewars_authority);
                    meta.updated_at = now_rfc3339();
                    let bytes = serde_json::to_vec_pretty(meta).unwrap_or_default();
                    let path = self.meta_path(&sid);
                    let _ = write_atomic_private(&path, &bytes);
                }
                self.push_config_event();
                self.push_sessions_event();
            }
            ChatCommand::ConfirmProposal {
                session_id,
                turn_id,
                card_id,
            } => {
                self.handle_proposal_confirm(ctx, session_id, turn_id, card_id);
            }
            ChatCommand::RefreshProposal { .. } => {}
            ChatCommand::DiscardProposal {
                session_id,
                turn_id,
                card_id,
            } => {
                self.handle_proposal_discard(&session_id, &turn_id, &card_id);
            }
            ChatCommand::EmergencyStopRover => {
                if let Some(sid) = self.selected_session.clone() {
                    self.stop_active_mission_if_any(&sid, "Halted via STOP Rover");
                }
                self.trigger_emergency_stop(ctx);
            }
            ChatCommand::ConfirmRoverUnplugged => {
                self.trigger_confirm_unplugged(ctx);
            }
            ChatCommand::ClearRoverPins => {
                self.trigger_clear_pins(ctx);
            }
            ChatCommand::PowerOffRover => {
                if let Some(sid) = self.selected_session.clone() {
                    self.stop_active_mission_if_any(&sid, "Powering off rover");
                }
                self.trigger_power_off(ctx);
            }
            ChatCommand::SaveNotes {
                session_id,
                content,
            } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.session_notes_path(&session_id) {
                    if content.len() > 16 * 1024 {
                        self.pending_events
                            .push(ChatEvent::Error(Some("Notes exceed 16 KiB limit.".into())));
                        return;
                    }
                    if let Some(parent) = path.parent() {
                        let _ = ensure_private_dir(parent);
                    }
                    if let Err(err) = write_atomic_private(&path, content.as_bytes()) {
                        self.pending_events.push(ChatEvent::Error(Some(format!(
                            "Failed to save notes: {err}"
                        ))));
                    } else {
                        self.pending_events.push(ChatEvent::Error(None));
                        self.push_notes_event(&session_id);
                    }
                }
            }
            ChatCommand::ClearNotes { session_id } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.session_notes_path(&session_id) {
                    match fs::remove_file(&path) {
                        Ok(()) => {
                            self.pending_events.push(ChatEvent::Error(None));
                            self.push_notes_event(&session_id);
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            self.pending_events.push(ChatEvent::Error(None));
                            self.push_notes_event(&session_id);
                        }
                        Err(err) => {
                            self.pending_events.push(ChatEvent::Error(Some(format!(
                                "Failed to clear notes: {err}"
                            ))));
                        }
                    }
                }
            }
            ChatCommand::RefreshScratch { session_id } => {
                self.push_scratch_event(&session_id, None, None);
            }
            ChatCommand::ReadScratchFile { session_id, path } => {
                if let Some(root) = self.session_scratch_root(&session_id) {
                    let preview = read_scratch_preview(&root.join("work"), &path);
                    self.push_scratch_event(&session_id, Some(path), Some(preview));
                }
            }
            ChatCommand::ClearScratch { session_id } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(root) = self.session_scratch_root(&session_id) {
                    match clear_scratch_work_dir(&root.join("work")) {
                        Ok(()) => {
                            self.pending_events.push(ChatEvent::Error(None));
                            self.push_scratch_event(&session_id, None, None);
                        }
                        Err(err) => {
                            self.pending_events.push(ChatEvent::Error(Some(format!(
                                "Failed to clear scratchpad: {err}"
                            ))));
                        }
                    }
                }
            }
            ChatCommand::SetMemoryEnabled(enabled) => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let mut store = DurableMemoryStore::load(&path);
                    store.enabled = enabled;
                    if let Err(err) = store.save(&path) {
                        self.pending_events.push(ChatEvent::Error(Some(format!(
                            "Failed to toggle durable memory: {err}"
                        ))));
                    } else {
                        self.pending_events.push(ChatEvent::Error(None));
                        self.push_memory_event();
                    }
                }
            }
            ChatCommand::UpsertMemory {
                key,
                topic,
                summary,
                pinned,
            } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let mut store = DurableMemoryStore::load(&path);
                    match store.upsert(&key, &topic, &summary, pinned, &now_rfc3339()) {
                        Ok(_) => {
                            if let Err(err) = store.save(&path) {
                                self.pending_events.push(ChatEvent::Error(Some(format!(
                                    "Failed to save durable memory: {err}"
                                ))));
                            } else {
                                self.pending_events.push(ChatEvent::Error(None));
                                self.push_memory_event();
                            }
                        }
                        Err(err) => {
                            self.pending_events.push(ChatEvent::Error(Some(err)));
                        }
                    }
                }
            }
            ChatCommand::ForgetMemory { key } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let mut store = DurableMemoryStore::load(&path);
                    store.forget(&key);
                    if let Err(err) = store.save(&path) {
                        self.pending_events.push(ChatEvent::Error(Some(format!(
                            "Failed to update durable memory: {err}"
                        ))));
                    } else {
                        self.pending_events.push(ChatEvent::Error(None));
                        self.push_memory_event();
                    }
                }
            }
            ChatCommand::ToggleMemoryPin { key } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let mut store = DurableMemoryStore::load(&path);
                    if store.toggle_pin(&key, &now_rfc3339()) {
                        if let Err(err) = store.save(&path) {
                            self.pending_events.push(ChatEvent::Error(Some(format!(
                                "Failed to update durable memory: {err}"
                            ))));
                        } else {
                            self.pending_events.push(ChatEvent::Error(None));
                            self.push_memory_event();
                        }
                    }
                }
            }
            ChatCommand::WipeMemory => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let mut store = DurableMemoryStore::load(&path);
                    store.wipe();
                    if let Err(err) = store.save(&path) {
                        self.pending_events.push(ChatEvent::Error(Some(format!(
                            "Failed to wipe durable memory: {err}"
                        ))));
                    } else {
                        self.pending_events.push(ChatEvent::Error(None));
                        self.push_memory_event();
                    }
                }
            }
            ChatCommand::LoadMemoryFixture { fixture_id } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let fixtures_dir = fixtures_dir_for_memory_file(&path);
                    match load_fixture_entries(&fixtures_dir, &fixture_id) {
                        Ok((_label, entries)) => {
                            let mut store = DurableMemoryStore::load(&path);
                            store.entries = entries;
                            store.sort_entries();
                            if let Err(err) = store.save(&path) {
                                self.pending_events.push(ChatEvent::Error(Some(format!(
                                    "Failed to load memory fixture: {err}"
                                ))));
                            } else {
                                self.pending_events.push(ChatEvent::Error(None));
                                self.push_memory_event();
                            }
                        }
                        Err(err) => {
                            self.pending_events.push(ChatEvent::Error(Some(err)));
                        }
                    }
                }
            }
            ChatCommand::SaveMemoryFixture { name } => {
                if self.active_turn.is_some() {
                    return;
                }
                if let Some(path) = self.durable_memory_path() {
                    let store = DurableMemoryStore::load(&path);
                    let fixtures_dir = fixtures_dir_for_memory_file(&path);
                    match save_custom_fixture(&fixtures_dir, &name, &store.entries) {
                        Ok(_) => {
                            self.pending_events.push(ChatEvent::Error(None));
                            self.push_memory_event();
                        }
                        Err(err) => {
                            self.pending_events.push(ChatEvent::Error(Some(err)));
                        }
                    }
                }
            }
            ChatCommand::StartBehavior {
                session_id,
                behavior,
                max_stops,
                return_home,
            } => {
                if self.active_turn.is_some() {
                    return;
                }
                let sid = match session_id.or_else(|| self.selected_session.clone()) {
                    Some(existing) if self.sessions.iter().any(|s| s.id == existing) => existing,
                    _ => {
                        let mode =
                            (self.config.preset == ChatPreset::Mouse).then_some(self.motion_mode);
                        match self.create_session(mode) {
                            Ok(meta) => {
                                let id = meta.id;
                                self.push_sessions_event();
                                self.push_history_event(&id);
                                id
                            }
                            Err(err) => {
                                self.pending_events.push(ChatEvent::Error(Some(format!(
                                    "create session failed: {err}"
                                ))));
                                return;
                            }
                        }
                    }
                };
                let jdir = self.session_journal_dir(&sid);
                let cfg = BehaviorConfig {
                    max_stops: max_stops.clamp(1, 8),
                    return_home,
                    ..Default::default()
                };
                let mission = MissionState::start(behavior, cfg);
                let prompt = mission.build_phase_prompt(self.motion_mode);
                if let Err(err) = mission.save(&jdir) {
                    self.pending_events.push(ChatEvent::Error(Some(format!(
                        "Failed to start behavior: {err}"
                    ))));
                    return;
                }
                self.pending_events.push(ChatEvent::Error(None));
                self.push_mission_event(&sid);
                self.start_turn(ctx, Some(sid), prompt);
            }
            ChatCommand::PauseBehavior { session_id } => {
                let jdir = self.session_journal_dir(&session_id);
                if let Some(mut mission) = MissionState::load(&jdir)
                    && mission.status == MissionStatus::Running
                {
                    mission.status = MissionStatus::Paused;
                    mission.last_note =
                        Some("Paused after current step — steer via chat or click Resume".into());
                    let _ = mission.save(&jdir);
                    self.push_mission_event(&session_id);
                }
            }
            ChatCommand::ResumeBehavior { session_id } => {
                if self.active_turn.is_some() {
                    return;
                }
                let jdir = self.session_journal_dir(&session_id);
                if let Some(mut mission) = MissionState::load(&jdir)
                    && matches!(
                        mission.status,
                        MissionStatus::Paused | MissionStatus::WaitingConfirmation
                    )
                {
                    mission.status = MissionStatus::Running;
                    mission.last_note = None;
                    mission.last_tether_state = None;
                    mission.last_motion_armed = None;
                    let prompt = mission.build_phase_prompt(self.motion_mode);
                    let _ = mission.save(&jdir);
                    self.push_mission_event(&session_id);
                    self.start_turn(ctx, Some(session_id), prompt);
                }
            }
            ChatCommand::StopBehavior { session_id } => {
                if let Some(turn) = &self.active_turn {
                    turn.cancel.store(true, Ordering::Release);
                }
                self.stop_active_mission_if_any(&session_id, "Stopped by operator");
            }
            ChatCommand::DismissBehavior { session_id } => {
                let jdir = self.session_journal_dir(&session_id);
                if let Some(mut mission) = MissionState::load(&jdir) {
                    mission.status = MissionStatus::Idle;
                    mission.last_note = None;
                    let _ = mission.save(&jdir);
                    self.push_mission_event(&session_id);
                }
            }
            ChatCommand::RefreshJournal { session_id } => {
                self.push_journal_event(&session_id);
            }
            ChatCommand::ClearJournal { session_id } => {
                if self.active_turn.is_some() {
                    return;
                }
                let jdir = self.session_journal_dir(&session_id);
                let mut store = JournalStore::load(&jdir);
                if let Err(err) = store.clear(&jdir) {
                    self.pending_events.push(ChatEvent::Error(Some(format!(
                        "Failed to clear journal: {err}"
                    ))));
                } else {
                    self.pending_events.push(ChatEvent::Error(None));
                    self.push_journal_event(&session_id);
                }
            }
            ChatCommand::ClosePanel => {}
        }
    }
}

/// Pure reducer converting `playtime-chat --json` event lines into incremental
/// [`ChatTurn`] and [`ChatContextSummary`] updates.
pub struct TurnStreamReducer {
    pub turn: ChatTurn,
    pub usage: TurnUsage,
    pub live_status: Option<String>,
    pub compactions: u64,
    pub context_tokens: Option<u64>,
    pub trigger_percent: u64,
    pub preset: ChatPreset,
    pub motion_mode: MotionMode,
    in_compaction: bool,
    pending_tool_name: Option<String>,
    pending_tool_args: Option<Value>,
}

/// Image reference emitted by a Mouse tool result (`look`, `panorama`,
/// or `get_map_image`) for inline display in [`crate::ChatPanel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MouseImageRef {
    pub sha256: Option<String>,
    pub ext: &'static str,
    pub label: String,
    pub fallback_snapshot: bool,
}

/// Side effect noticed while reducing one `--json` line (e.g., attach exact
/// tool-rendered images saved under `<playtime_session>/tool-images/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamHook {
    AttachMouseImages(Vec<MouseImageRef>),
}

impl TurnStreamReducer {
    pub fn new(
        turn: ChatTurn,
        preset: ChatPreset,
        motion_mode: MotionMode,
        context_tokens: Option<u64>,
        trigger_percent: u64,
    ) -> Self {
        let usage = TurnUsage {
            context_tokens,
            ..Default::default()
        };
        Self {
            turn,
            usage,
            live_status: Some("Starting turn…".into()),
            compactions: 0,
            context_tokens,
            trigger_percent: if trigger_percent == 0 {
                75
            } else {
                trigger_percent
            },
            preset,
            motion_mode,
            in_compaction: false,
            pending_tool_name: None,
            pending_tool_args: None,
        }
    }

    pub fn context_summary(&self) -> Option<ChatContextSummary> {
        let total = self.usage.context_tokens.or(self.context_tokens);
        let used = self.usage.context_input_tokens;
        if total.is_none() && used.is_none() && self.compactions == 0 {
            return None;
        }
        let percent = match (used, total) {
            (Some(u), Some(t)) if t > 0 => Some((u.saturating_mul(100) / t).min(100)),
            _ => None,
        };
        Some(ChatContextSummary {
            context_tokens: total,
            used_tokens: used,
            percent,
            trigger_percent: self.trigger_percent,
            trigger_tokens: None,
            compactions: self.compactions,
        })
    }

    /// Apply one newline-delimited JSON line emitted by `playtime-chat --json`.
    pub fn apply_json_line(&mut self, raw_line: &str) -> Option<StreamHook> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let envelope: Value = serde_json::from_str(trimmed).ok()?;
        let event = envelope.get("event")?;
        match event["type"].as_str()? {
            "chunk" => {
                if self.in_compaction {
                    self.live_status = Some("compacting context".into());
                    return None;
                }
                if let Some(thinking) = event["chunk"]["thinking"].as_str()
                    && !thinking.is_empty()
                {
                    append_bounded(&mut self.turn.thinking_text, thinking, MAX_TEXT_BYTES);
                    self.live_status = Some("thinking".into());
                }
                if let Some(content) = event["chunk"]["content"].as_str()
                    && !content.is_empty()
                {
                    append_bounded(&mut self.turn.assistant_text, content, MAX_TEXT_BYTES);
                    self.live_status = Some("responding".into());
                }
                None
            }
            "effect" => {
                let kind = &event["effect"]["kind"];
                let tool_obj = extract_effect_variant(kind, "tool", "Tool");
                let model_obj = extract_effect_variant(kind, "model", "Model");
                let is_compaction_model = model_obj.is_some_and(|m| {
                    m["purpose"]
                        .as_str()
                        .is_some_and(|p| p.eq_ignore_ascii_case("compaction"))
                });
                if (tool_obj.is_some() || (model_obj.is_some() && !is_compaction_model))
                    && !self.turn.assistant_text.is_empty()
                    && !self.turn.assistant_text.ends_with("\n\n")
                {
                    let sep = if self.turn.assistant_text.ends_with('\n') {
                        "\n"
                    } else {
                        "\n\n"
                    };
                    append_bounded(&mut self.turn.assistant_text, sep, MAX_TEXT_BYTES);
                }
                if let Some(model) = model_obj {
                    self.usage.model_calls = Some(self.usage.model_calls.unwrap_or(0) + 1);
                    if let Some(bound) = model["context_input_bound"].as_u64() {
                        self.usage.context_input_tokens = Some(bound);
                    }
                    self.in_compaction = is_compaction_model;
                    if is_compaction_model {
                        self.usage.compacted = true;
                        self.compactions = self.compactions.saturating_add(1);
                        self.live_status = Some("compacting context".into());
                    } else {
                        self.live_status = Some("thinking".into());
                    }
                    self.turn.usage = Some(self.usage.clone());
                }
                if let Some(tool) = tool_obj {
                    self.in_compaction = false;
                    let name = tool["name"].as_str().unwrap_or("tool").to_owned();
                    let args = tool.get("arguments").cloned().unwrap_or(Value::Null);
                    let idx = self.turn.tools.len() + 1;
                    let detail = (!args.is_null())
                        .then(|| serde_json::to_string_pretty(&args).ok())
                        .flatten()
                        .map(|s| truncate_chars(&s, MAX_DETAIL_CHARS));
                    self.turn.tools.push(ToolTrace {
                        index: idx,
                        name: name.clone(),
                        status: ToolStatus::Running,
                        summary: None,
                        detail,
                        spatial: None,
                        started_at_ms: Some(now_unix_ms()),
                        elapsed_ms: None,
                    });
                    self.live_status = Some(format!("tool:{name}"));
                    self.pending_tool_name = Some(name);
                    self.pending_tool_args = Some(args);
                }
                None
            }
            "tool_result" => {
                let val = &event["value"];
                let ok = tool_result_ok(val);
                let summary = summarize_tool_result(val);
                let tool_name = self.pending_tool_name.take();
                let tool_args = self.pending_tool_args.take();
                if let Some(last) = self.turn.tools.last_mut() {
                    last.status = if ok {
                        ToolStatus::Done
                    } else {
                        ToolStatus::Error
                    };
                    if let Some(started) = last.started_at_ms {
                        last.elapsed_ms = Some(now_unix_ms().saturating_sub(started));
                    }
                    last.summary = Some(summary);
                    if self.preset == ChatPreset::Mouse
                        && let Some(name) = tool_name.as_deref()
                    {
                        last.spatial = extract_mouse_spatial(name, val);
                    }
                    if let Ok(pretty) = serde_json::to_string_pretty(val) {
                        let clipped = truncate_chars(&pretty, MAX_DETAIL_CHARS);
                        last.detail = Some(match last.detail.take() {
                            Some(args_str) => format!("args:\n{args_str}\n\nresult:\n{clipped}"),
                            None => clipped,
                        });
                    }
                }
                if tool_name.as_deref() == Some("scratch_run")
                    && let Some(previews) = val["preview_images"].as_array()
                {
                    let refs: Vec<MouseImageRef> = previews
                        .iter()
                        .filter_map(|p| {
                            let sha = p["sha256"].as_str()?.to_owned();
                            let ext = match p["ext"].as_str() {
                                Some("jpg" | "jpeg") => "jpg",
                                _ => "png",
                            };
                            let path = p["path"].as_str().unwrap_or("preview");
                            Some(MouseImageRef {
                                sha256: Some(sha),
                                ext,
                                label: format!("Scratch: {path}"),
                                fallback_snapshot: false,
                            })
                        })
                        .collect();
                    if !refs.is_empty() {
                        return Some(StreamHook::AttachMouseImages(refs));
                    }
                }
                if self.preset == ChatPreset::Pmttm {
                    if self.motion_mode == MotionMode::ReadOnly
                        && val["reason"].as_str() == Some("print_control_disabled")
                        && let Some(card) =
                            build_pmttm_proposal(&self.turn.id, self.turn.proposals.len() + 1, val)
                    {
                        self.turn.proposals.push(card);
                    }
                    if ok && tool_name.as_deref() == Some("look") {
                        let sha256 = val["sha256"].as_str().map(str::to_owned);
                        if sha256.is_some() {
                            return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                                sha256,
                                ext: "jpg",
                                label: "CORE One+ camera".into(),
                                fallback_snapshot: false,
                            }]));
                        }
                    }
                    if ok && tool_name.as_deref() == Some("get_run") {
                        let sha256 = val["frame_sha256"].as_str().map(str::to_owned);
                        if sha256.is_some() {
                            let label = val["frame_attached"]
                                .as_str()
                                .map(|f| format!("Run frame · {f}"))
                                .unwrap_or_else(|| "Run frame".into());
                            return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                                sha256,
                                ext: "jpg",
                                label,
                                fallback_snapshot: false,
                            }]));
                        }
                    }
                }
                if self.preset == ChatPreset::Mouse {
                    merge_mouse_telemetry(
                        self.turn.telemetry.get_or_insert_with(Default::default),
                        tool_name.as_deref(),
                        tool_args.as_ref(),
                        val,
                        ok,
                    );
                    if ok
                        && tool_name.as_deref() == Some("set_display")
                        && let Some(sha) = val["oled_preview_sha256"].as_str()
                    {
                        let label = if let Some(n) = val["animation"]["frame_count"]
                            .as_u64()
                            .or_else(|| val["oled"]["animation"]["frame_count"].as_u64())
                        {
                            format!("OLED animation ({n} frames)")
                        } else {
                            "OLED bitmap (128×32)".into()
                        };
                        return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                            sha256: Some(sha.to_owned()),
                            ext: "png",
                            label,
                            fallback_snapshot: false,
                        }]));
                    }
                    if tool_name.as_deref() == Some("memory")
                        && val["pending_confirmation"] == true
                        && let Some(card) = build_mouse_memory_proposal(
                            &self.turn.id,
                            self.turn.proposals.len() + 1,
                            val,
                        )
                    {
                        self.turn.proposals.push(card);
                    }
                    if tool_name.as_deref() == Some("power_off")
                        && val["pending_confirmation"] == true
                        && let Some(card) = build_mouse_power_off_proposal(
                            &self.turn.id,
                            self.turn.proposals.len() + 1,
                            val,
                        )
                    {
                        self.turn.proposals.push(card);
                    }
                    if self.motion_mode == MotionMode::ReadOnly
                        && val["reason"].as_str() == Some("motion_disabled")
                        && let Some(name) = tool_name.as_deref()
                        && let Some(card) = build_mouse_motion_proposal(
                            &self.turn.id,
                            self.turn.proposals.len() + 1,
                            name,
                            tool_args.as_ref().unwrap_or(&Value::Null),
                        )
                    {
                        self.turn.proposals.push(card);
                    }
                    if ok && tool_name.as_deref() == Some("look_arena") {
                        let sha256 = val["sha256"].as_str().map(str::to_owned);
                        if sha256.is_some() {
                            return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                                sha256,
                                ext: "jpg",
                                label: "Arena camera (overhead)".into(),
                                fallback_snapshot: false,
                            }]));
                        }
                    }
                    if ok && tool_name.as_deref() == Some("look") {
                        let label = val["camera_mount"]
                            .as_str()
                            .map(|m| format!("Mouse look ({m})"))
                            .unwrap_or_else(|| "Mouse look".into());
                        let ext = if val["source"].as_str() == Some("simulated") {
                            "png"
                        } else {
                            "jpg"
                        };
                        let sha256 = val["sha256"].as_str().map(str::to_owned);
                        return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                            sha256,
                            ext,
                            label,
                            fallback_snapshot: true,
                        }]));
                    }
                    if ok && tool_name.as_deref() == Some("panorama") {
                        let frames: Vec<MouseImageRef> = val["frames"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .filter_map(|(i, f)| {
                                let sha = f["sha256"].as_str()?.to_owned();
                                let ext = if f["source"].as_str() == Some("simulated") {
                                    "png"
                                } else {
                                    "jpg"
                                };
                                let label = f["pan_deg"]
                                    .as_f64()
                                    .map(|p| format!("Panorama pan {p:+.0}°"))
                                    .unwrap_or_else(|| format!("Panorama #{}", i + 1));
                                Some(MouseImageRef {
                                    sha256: Some(sha),
                                    ext,
                                    label,
                                    fallback_snapshot: false,
                                })
                            })
                            .collect();
                        if !frames.is_empty() {
                            return Some(StreamHook::AttachMouseImages(frames));
                        }
                    }
                    if ok && tool_name.as_deref() == Some("get_map_image") {
                        let rev = val["space"]["revision"].as_u64();
                        let label = match rev {
                            Some(r) => format!("Mouse map rev {r}"),
                            None => "Mouse map".into(),
                        };
                        let sha256 = val["image_sha256"].as_str().map(str::to_owned);
                        if sha256.is_some() {
                            return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                                sha256,
                                ext: "png",
                                label,
                                fallback_snapshot: false,
                            }]));
                        }
                    }
                    if ok
                        && tool_name.as_deref() == Some("recall_view")
                        && val["mode"].as_str() == Some("recall")
                        && let Some(sha) = val["sha256"].as_str()
                    {
                        let ext = match val["ext"].as_str() {
                            Some("jpg" | "jpeg") => "jpg",
                            _ => "png",
                        };
                        let vid = val["view_id"].as_str().unwrap_or("view");
                        let lbl = val["label"].as_str().unwrap_or("");
                        let label = if lbl.is_empty() {
                            format!("Recalled {vid}")
                        } else {
                            format!("Recalled {vid} · {lbl}")
                        };
                        return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                            sha256: Some(sha.to_owned()),
                            ext,
                            label,
                            fallback_snapshot: false,
                        }]));
                    }
                    if matches!(
                        tool_name.as_deref(),
                        Some(
                            "step"
                                | "move_path"
                                | "navigate_to_viewpoint"
                                | "goto"
                                | "orbit_landmark"
                        )
                    ) && val["look_after"]["ok"] == true
                        && let Some(sha) = val["look_after"]["sha256"].as_str()
                    {
                        let ext = match val["look_after"]["ext"].as_str() {
                            Some("jpg" | "jpeg") => "jpg",
                            _ => "png",
                        };
                        let vid = val["look_after"]["view_id"].as_str();
                        let label = match (tool_name.as_deref(), vid) {
                            (Some(t), Some(v)) => format!("After {t} ({v})"),
                            (Some(t), None) => format!("After {t}"),
                            _ => "Post-move look".into(),
                        };
                        return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                            sha256: Some(sha.to_owned()),
                            ext,
                            label,
                            fallback_snapshot: false,
                        }]));
                    }
                    if tool_name.as_deref() == Some("survey_from_here") {
                        let mut refs = Vec::new();
                        let is_sector = val["mode"].as_str() == Some("sector");
                        let prefix = if is_sector { "Sector" } else { "360°" };
                        let suffix = match (
                            val["stops_completed"].as_u64(),
                            val["stops_requested"].as_u64(),
                        ) {
                            (Some(done), Some(req)) => format!(" ({done}/{req} stops)"),
                            _ => String::new(),
                        };
                        if let Some(sha) = val["panorama_sha256"].as_str() {
                            refs.push(MouseImageRef {
                                sha256: Some(sha.to_owned()),
                                ext: "jpg",
                                label: format!("{prefix} Survey Panorama{suffix}"),
                                fallback_snapshot: false,
                            });
                        }
                        if let Some(sha) = val["depth_ring_sha256"].as_str() {
                            refs.push(MouseImageRef {
                                sha256: Some(sha.to_owned()),
                                ext: "png",
                                label: format!("{prefix} Depth + LiDAR Ring{suffix}"),
                                fallback_snapshot: false,
                            });
                        }
                        if !refs.is_empty() {
                            return Some(StreamHook::AttachMouseImages(refs));
                        }
                    }
                }
                if self.preset == ChatPreset::Spacewars {
                    if val["pending_confirmation"] == true
                        && let Some(name) = tool_name.as_deref()
                        && let Some(card) = build_spacewars_proposal(
                            &self.turn.id,
                            self.turn.proposals.len() + 1,
                            name,
                            val,
                        )
                    {
                        self.turn.proposals.push(card);
                    }
                    if ok
                        && tool_name.as_deref() == Some("spacewars_screenshot")
                        && let Some(sha) = val["sha256"].as_str()
                    {
                        let label = match (val["screen"].as_str(), val["clock_event"].as_str()) {
                            (Some(scr), Some(ev)) => format!("Space Wars ({scr} · {ev})"),
                            (Some(scr), None) => format!("Space Wars ({scr})"),
                            _ => "Space Wars screenshot".into(),
                        };
                        return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                            sha256: Some(sha.to_owned()),
                            ext: "png",
                            label,
                            fallback_snapshot: false,
                        }]));
                    }
                    if ok
                        && tool_name.as_deref() == Some("spacewars_stage_session")
                        && let Some(sha) = val["snapshot_image"]["sha256"].as_str()
                        && sha.len() == 64
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        let label = match (val["sim_tick"].as_u64(), val["sim_seconds"].as_f64()) {
                            (Some(t), Some(s)) => format!("Space Wars stage (tick {t}, {s:.2}s)"),
                            (Some(t), None) => format!("Space Wars stage (tick {t})"),
                            _ => "Space Wars stage snapshot".into(),
                        };
                        return Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                            sha256: Some(sha.to_owned()),
                            ext: "png",
                            label,
                            fallback_snapshot: false,
                        }]));
                    }
                }
                None
            }
            "stopped" => {
                self.in_compaction = false;
                let result = &event["result"];
                let reason = result["reason"].as_str().unwrap_or("unknown").to_owned();
                if let Some(gen_toks) = result["usage"]["known_generated_tokens"].as_u64() {
                    self.usage.generated_tokens = Some(gen_toks);
                }
                if let Some(elapsed) = result["elapsed_ms"].as_u64() {
                    self.usage.elapsed_ms = Some(elapsed);
                }
                if !self.usage.is_empty() {
                    self.turn.usage = Some(self.usage.clone());
                }
                let finished_ok = reason.eq_ignore_ascii_case("agent_finished")
                    || reason.eq_ignore_ascii_case("AgentFinished");
                self.turn.stop_reason = Some(reason);
                if !finished_ok {
                    self.turn.needs_recovery = true;
                }
                None
            }
            _ => None,
        }
    }
}

fn merge_mouse_telemetry(
    tel: &mut TurnTelemetry,
    tool_name: Option<&str>,
    tool_args: Option<&Value>,
    val: &Value,
    ok: bool,
) {
    if let Some(v) = val["battery_v"]
        .as_f64()
        .or_else(|| val["body"]["battery_v"].as_f64())
        .filter(|v| v.is_finite())
    {
        tel.battery_v = Some(v);
    }
    if let Some(s) = val["soc_pct"]
        .as_f64()
        .or_else(|| val["body"]["soc_pct"].as_f64())
        .filter(|v| v.is_finite())
    {
        tel.soc_pct = Some(s);
    }
    if let Some(t) = val["tether_state"]
        .as_str()
        .or_else(|| val["body"]["tether_state"].as_str())
    {
        tel.tether_state = Some(t.to_owned());
    }
    if let Some(armed) = val["motion_armed"]
        .as_bool()
        .or_else(|| val["body"]["motion_armed"].as_bool())
    {
        tel.motion_armed = Some(armed);
    }
    for pose_val in [
        &val["end_pose"],
        &val["pose"],
        &val["space"]["pose"],
        &val["world"]["pose"],
        &val["body"]["world"]["pose"],
    ] {
        if let (Some(x), Some(y)) = (
            pose_val.get("x_m").and_then(Value::as_f64),
            pose_val.get("y_m").and_then(Value::as_f64),
        ) && x.is_finite()
            && y.is_finite()
        {
            tel.x_m = Some(x);
            tel.y_m = Some(y);
            if let Some(h) = pose_val
                .get("heading_deg")
                .or_else(|| pose_val.get("yaw_deg"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            {
                tel.heading_deg = Some(h);
            }
        }
    }
    if let Some(vid) = val["view_id"]
        .as_str()
        .or_else(|| val["look_after"]["view_id"].as_str())
    {
        tel.view_id = Some(vid.to_owned());
    }
    if val["reason"].as_str() == Some("tether_not_disconnected") {
        tel.tether_blocked = true;
    }
    let is_pivot_step = tool_name == Some("step")
        && (tool_args.and_then(|a| a["kind"].as_str()) == Some("pivot")
            || val["move"]
                .as_str()
                .or_else(|| val["move_spec"].as_str())
                .is_some_and(|m| m.starts_with("pivot:"))
            || (val["travel_cm"].as_f64() == Some(0.0)
                && val["gyro_deg"]
                    .as_f64()
                    .is_some_and(|g| g.is_finite() && g.abs() >= 1.0)));
    if matches!(
        tool_name,
        Some("goto" | "navigate_to_viewpoint" | "move_path" | "step" | "orbit_landmark")
    ) && ok
        && !is_pivot_step
        && val["dry_run"] != true
        && val["ok"] == true
    {
        tel.motion_succeeded = true;
    }
}

fn extract_mouse_spatial(tool_name: &str, val: &Value) -> Option<MouseSpatialAnnotation> {
    match tool_name {
        "survey_from_here" => {
            let start = val.get("start_pose")?;
            let start_x_m = start["x_m"].as_f64()?;
            let start_y_m = start["y_m"].as_f64()?;
            let start_heading_deg = start["heading_deg"].as_f64().unwrap_or(0.0);
            if !start_x_m.is_finite() || !start_y_m.is_finite() || !start_heading_deg.is_finite() {
                return None;
            }
            let stops: Vec<SurveyStopAnnotation> = val["stops"]
                .as_array()?
                .iter()
                .filter_map(|s| {
                    let index = s["index"].as_u64()?;
                    let bearing_deg = s["bearing_deg"].as_f64()?;
                    let heading_deg = s["heading_deg"]
                        .as_f64()
                        .unwrap_or(start_heading_deg + bearing_deg);
                    let forward_clearance_m = s["forward_clearance_m"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v > 0.0);
                    let tof = s.get("tof");
                    let low_cells = tof.and_then(|t| t["low_cells"].as_u64()).unwrap_or(0);
                    let drop_cells = tof.and_then(|t| t["drop_cells"].as_u64()).unwrap_or(0);
                    let nearest_low_m = tof
                        .and_then(|t| t["nearest_low_mm"].as_f64())
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .map(|mm| mm / 1000.0);
                    Some(SurveyStopAnnotation {
                        index,
                        bearing_deg,
                        heading_deg,
                        forward_clearance_m,
                        low_hazard: low_cells > 0 || drop_cells > 0,
                        nearest_low_m,
                    })
                })
                .collect();
            (!stops.is_empty()).then_some(MouseSpatialAnnotation::Survey {
                start_x_m,
                start_y_m,
                start_heading_deg,
                stops,
            })
        }
        "goto" | "orbit_landmark" | "navigate_to_viewpoint" | "move_path" => {
            let plan = val
                .get("plan")
                .filter(|v| v.is_object())
                .or_else(|| val.get("initial_plan").filter(|v| v.is_object()))?;
            let mut world_waypoints: Vec<[f64; 2]> = plan
                .get("world_waypoints")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|pt| {
                            let a = pt.as_array()?;
                            let x = a.first()?.as_f64()?;
                            let y = a.get(1)?.as_f64()?;
                            (x.is_finite() && y.is_finite()).then_some([x, y])
                        })
                        .collect()
                })
                .unwrap_or_default();
            if world_waypoints.is_empty()
                && let Some(goal) = plan.get("goal_world").and_then(Value::as_array)
                && let (Some(x), Some(y)) = (
                    goal.first().and_then(Value::as_f64),
                    goal.get(1).and_then(Value::as_f64),
                )
                && x.is_finite()
                && y.is_finite()
            {
                world_waypoints.push([x, y]);
            }
            if world_waypoints.is_empty() {
                return None;
            }
            let dry_run = val["dry_run"].as_bool().unwrap_or(false);
            let label = if dry_run {
                format!("{tool_name} (preview)")
            } else {
                tool_name.to_owned()
            };
            Some(MouseSpatialAnnotation::PlannedRoute {
                label,
                dry_run,
                world_waypoints,
            })
        }
        _ => None,
    }
}

fn extract_effect_variant<'a>(kind: &'a Value, lower: &str, upper: &str) -> Option<&'a Value> {
    if kind["kind"].as_str() == Some(lower) {
        kind.get("data")
    } else if kind["type"].as_str() == Some(lower) {
        Some(kind)
    } else {
        kind.get(upper).or_else(|| kind.get(lower))
    }
}

fn tool_result_ok(val: &Value) -> bool {
    if val["ok"] == false || val["vetoed"] == true {
        return false;
    }
    if val.get("error").is_some_and(|e| !e.is_null()) {
        return false;
    }
    if let Some(code) = val["exit_code"].as_i64() {
        return code == 0;
    }
    true
}

fn summarize_tool_result(val: &Value) -> String {
    if let Some(reason) = val["reason"].as_str()
        && val["ok"] == false
    {
        if reason == "motion_disabled" {
            return "motion_disabled — queued for Confirm & Run".into();
        }
        if reason == "app_control_disabled" {
            return "App: Read-only — queued for Confirm & Run".into();
        }
        if reason == "training_mutation_requires_confirmation" {
            return "Training: Confirm — queued for Confirm & Run".into();
        }
        return reason.to_owned();
    }
    if let Some(err) = val["error"].as_str() {
        return truncate_chars(err, 120);
    }
    if val["pending_confirmation"] == true {
        if val["action"].as_str() == Some("power_off") {
            return "queued Confirm & Power Off".into();
        }
        let key = val["key"].as_str().unwrap_or("memory");
        return match val["action"].as_str() {
            Some("remember") => format!("queued Confirm & Save: {key}"),
            Some("forget") => format!("queued Confirm & Forget: {key}"),
            _ => format!("queued confirmation: {key}"),
        };
    }
    if val.get("entries").and_then(Value::as_array).is_some()
        && let Some(count) = val["count"].as_u64()
    {
        if val["enabled"] == false {
            return "durable memory OFF".into();
        }
        return format!(
            "{count} durable memory entr{}",
            if count == 1 { "y" } else { "ies" }
        );
    }
    if val
        .get("runtime")
        .and_then(Value::as_str)
        .is_some_and(|r| r.starts_with("scratchpad-"))
    {
        if val["timed_out"] == true {
            return "python · timed out".into();
        }
        let code = val["exit_code"].as_i64().unwrap_or(-1);
        let ms = val["duration_ms"].as_u64().unwrap_or(0);
        let mut s = format!("python · exit {code} · {ms} ms");
        if let Some(previews) = val["preview_images"].as_array()
            && !previews.is_empty()
        {
            s.push_str(&format!(" · {} preview(s)", previews.len()));
        } else if let Some(files) = val["files"].as_array()
            && !files.is_empty()
        {
            s.push_str(&format!(" · {} file(s)", files.len()));
        }
        return s;
    }
    if let Some(root) = val["root"].as_str()
        && matches!(root, "scratch" | "in")
        && let Some(action) = val["action"].as_str()
    {
        return match action {
            "list" => {
                let count = val["count"].as_u64().unwrap_or(0);
                let total = val["total_bytes"].as_u64().unwrap_or(0);
                format!("/{root}: {count} file(s) ({total} B)")
            }
            "read" => {
                let path = val["path"].as_str().unwrap_or("file");
                let bytes = val["bytes"].as_u64().unwrap_or(0);
                format!("read /{root}/{path} ({bytes} B)")
            }
            "write" => {
                let path = val["path"].as_str().unwrap_or("file");
                let bytes = val["bytes_written"].as_u64().unwrap_or(0);
                format!("wrote /scratch/{path} ({bytes} B)")
            }
            "delete" => {
                let path = val["path"].as_str().unwrap_or("file");
                format!("deleted /scratch/{path}")
            }
            _ => format!("/{root} {action}"),
        };
    }
    if val["mode"].as_str() == Some("list") && val.get("views").and_then(Value::as_array).is_some()
    {
        let total = val["total_views"].as_u64().unwrap_or(0);
        return format!("{total} saved view(s)");
    }
    if val["mode"].as_str() == Some("recall")
        && let Some(vid) = val["view_id"].as_str()
    {
        let mut s = format!("recalled {vid}");
        if let Some(lms) = val["landmarks"].as_array()
            && !lms.is_empty()
        {
            let names: Vec<&str> = lms.iter().filter_map(Value::as_str).collect();
            if !names.is_empty() {
                s.push_str(&format!(" · {}", names.join(", ")));
            }
        }
        return s;
    }
    let mut parts = Vec::new();
    if val.get("oled").is_some() || val.get("leds").is_some() {
        let mut bits = Vec::new();
        if let Some(oled) = val.get("oled") {
            if oled["cleared"] == true {
                bits.push("OLED cleared".into());
            } else if let Some(n) = val["animation"]["frame_count"]
                .as_u64()
                .or_else(|| oled["animation"]["frame_count"].as_u64())
            {
                if let Some(fps) = val["animation"]["fps"].as_f64() {
                    bits.push(format!("OLED (anim · {n}f · {fps:.1} fps)"));
                } else {
                    bits.push(format!("OLED (anim · {n} frames)"));
                }
            } else if oled["custom_bitmap"] == true || val.get("bitmap").is_some() {
                bits.push("OLED (128×32 bitmap)".into());
            } else if let Some(mood) = oled["mood"].as_str() {
                bits.push(format!("OLED ({mood})"));
            } else {
                bits.push("OLED updated".into());
            }
        }
        if let Some(leds) = val.get("leds") {
            let io4 = leds["io4"].as_u64().unwrap_or(0);
            let io5 = leds["io5"].as_u64().unwrap_or(0);
            bits.push(format!("LEDs {io4}/{io5}"));
        }
        if !bits.is_empty() {
            return bits.join(" · ");
        }
    }
    if let Some(v) = val["battery_v"].as_f64() {
        parts.push(format!("{v:.2} V"));
    }
    if let Some(t) = val["tether_state"].as_str() {
        parts.push(t.to_owned());
    }
    if let Some(c) = val["forward_clearance_m"].as_f64() {
        parts.push(format!("clr {c:.2} m"));
    }
    if val["moving_now"] == true {
        parts.push("MOVING".into());
    } else if val["motion_since_last_check"]["moved"] == true {
        parts.push("moved recently".into());
    }
    if val["mode"].as_str() == Some("trail_retrace") {
        if val["dry_run"] == true {
            if let Some(legs) = val["legs_planned"].as_u64() {
                parts.push(format!("retrace preview · {legs} leg(s)"));
            }
        } else if let (Some(done), Some(planned)) =
            (val["legs_completed"].as_u64(), val["legs_planned"].as_u64())
        {
            let status = if val["arrived"] == true {
                "arrived"
            } else {
                val["aborted_reason"].as_str().unwrap_or("partial")
            };
            parts.push(format!("retrace {done}/{planned} legs · {status}"));
        }
    }
    if let (Some(done), Some(req)) = (
        val["stops_completed"].as_u64(),
        val["stops_requested"].as_u64(),
    ) {
        let hazards = val["low_hazards"].as_array().map_or(0, Vec::len);
        let kind = if val["mode"].as_str() == Some("sector") {
            "sector"
        } else {
            "360°"
        };
        let mut s = if hazards > 0 {
            format!("{done}/{req} stops · {hazards} low hazard(s)")
        } else {
            format!("{done}/{req} stops · {kind} pano + depth")
        };
        if let Some(drift_m) = val["net_drift_m"].as_f64()
            && (drift_m >= 0.10 || val["drift_warning"].is_string())
        {
            s.push_str(&format!(" · drift {:.0}cm", drift_m * 100.0));
        }
        if let Some(abort) = val["aborted_reason"].as_str()
            && !abort.is_empty()
        {
            s.push_str(&format!(" · {abort}"));
        }
        parts.push(s);
    }
    if let Some(vid) = val["linked_view_id"].as_str() {
        parts.push(format!("linked {vid}"));
    }
    if val["look_after"]["ok"] == true {
        if let Some(vid) = val["look_after"]["view_id"].as_str() {
            parts.push(format!("+look ({vid})"));
        } else {
            parts.push("+look".into());
        }
    }
    if let Some(items) = val["data"]["items"]
        .as_array()
        .or_else(|| val["data"]["jobs"].as_array())
    {
        if let (Some(slots), Some(mode)) = (
            val["data"]["active_slots"].as_u64(),
            val["data"]["schedule_mode"].as_str(),
        ) {
            parts.push(format!("{} job(s) · {mode} · top {slots}", items.len()));
        } else {
            parts.push(format!("{} queue job(s)", items.len()));
        }
    } else if let Some(runs) = val["data"]["runs"].as_array() {
        parts.push(format!("{} catalog run(s)", runs.len()));
    } else if let Some(scenarios) = val["data"]["scenarios"]
        .as_array()
        .or_else(|| val["scenarios"].as_array())
    {
        parts.push(format!("{} scenario(s)", scenarios.len()));
    } else if let Some(done) = val["data"]["completed_generations"].as_u64() {
        let mut bits = vec![format!("gen {done}")];
        if let Some(tier) = val["data"]["current_tier"].as_u64() {
            bits.push(format!("T{tier}"));
        }
        if let Some(promos) = val["data"]["robust_promotions"].as_u64() {
            bits.push(format!("{promos} promos"));
        }
        if let Some(phase) = val["data"]["phase"].as_str() {
            bits.push(phase.to_owned());
        }
        parts.push(bits.join(" · "));
    }
    if let Some(scr) = val["data"]["screen"]
        .as_str()
        .or_else(|| val["screen"].as_str())
    {
        if let Some(scen) = val["data"]["active_scenario"].as_str() {
            parts.push(format!("{scr} ({scen})"));
        } else if scr == "launcher.training"
            && let Some(controls) = val["data"]["controls"].as_array()
        {
            let find_val = |id: &str| {
                controls
                    .iter()
                    .find(|c| c["id"].as_str() == Some(id))
                    .and_then(|c| c["value"].as_str())
            };
            match (find_val("training.view"), find_val("training.panel")) {
                (Some(v), Some(p)) if p != "replay" => parts.push(format!("{scr} ({v} · {p})")),
                (Some(v), _) => parts.push(format!("{scr} ({v})")),
                _ => parts.push(scr.to_owned()),
            }
        } else {
            parts.push(scr.to_owned());
        }
    }
    if let (Some(w), Some(h)) = (val["width"].as_u64(), val["height"].as_u64()) {
        parts.push(format!("{w}x{h}"));
    }
    if let Some(code) = val["exit_code"].as_i64() {
        parts.push(format!("exit {code}"));
    }
    if let Some(bytes) = val["bytes_written"].as_u64() {
        parts.push(format!("wrote {bytes} B"));
    }
    if !parts.is_empty() {
        return parts.join(" · ");
    }
    if val["ok"] == true {
        "ok".into()
    } else {
        "done".into()
    }
}

/// Build an operator confirmation card for a confirm-gated `memory` tool call
/// (`remember` -> `Confirm & Save`, `forget` -> `Confirm & Forget`).
pub fn build_mouse_memory_proposal(
    turn_id: &str,
    index: usize,
    val: &Value,
) -> Option<ProposalCard> {
    let key = val["key"].as_str()?;
    let id = format!("{turn_id}-memory-{index}");
    match val["action"].as_str()? {
        "remember" => {
            let topic = val["topic"].as_str().unwrap_or("lesson");
            let summary = val["summary"].as_str()?;
            let pinned = val["pinned"].as_bool().unwrap_or(false);
            let is_update = val["is_update"].as_bool().unwrap_or(false);
            let mut fields = vec![
                ("Key".into(), key.to_owned()),
                (
                    "Topic".into(),
                    if pinned {
                        format!("{topic} (pinned)")
                    } else {
                        topic.to_owned()
                    },
                ),
            ];
            if is_update
                && let Some(prev) = val["previous_summary"].as_str()
                && !prev.is_empty()
            {
                fields.push(("Previous".into(), prev.to_owned()));
            }
            fields.push(("Summary".into(), summary.to_owned()));
            Some(ProposalCard {
                id,
                action: "memory_remember".into(),
                label: if is_update {
                    format!("Update memory: {key}")
                } else {
                    format!("Remember: {key}")
                },
                rationale: "Mouse proposed saving a durable cross-session memory entry.".into(),
                fields,
                effects: vec![
                    "Saves to durable memory.json and auto-injects into future turns".into(),
                    "Pin, edit, wipe, or switch fixtures any time in the Memory drawer".into(),
                ],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({
                    "key": key,
                    "topic": topic,
                    "summary": summary,
                    "pinned": pinned,
                }),
            })
        }
        "forget" => {
            let mut fields = vec![("Key".into(), key.to_owned())];
            if let Some(topic) = val["topic"].as_str() {
                fields.push(("Topic".into(), topic.to_owned()));
            }
            if let Some(prev) = val["previous_summary"].as_str()
                && !prev.is_empty()
            {
                fields.push(("Current".into(), prev.to_owned()));
            }
            Some(ProposalCard {
                id,
                action: "memory_forget".into(),
                label: format!("Forget memory: {key}"),
                rationale: "Mouse proposed removing an entry from durable memory.".into(),
                fields,
                effects: vec!["Deletes this key from durable memory.json".into()],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"key": key}),
            })
        }
        _ => None,
    }
}

/// Build an operator confirmation card for a confirm-gated `power_off` tool call.
pub fn build_mouse_power_off_proposal(
    turn_id: &str,
    index: usize,
    val: &Value,
) -> Option<ProposalCard> {
    let reason = val["reason"].as_str().unwrap_or("operator_request");
    let id = format!("{turn_id}-poweroff-{index}");
    Some(ProposalCard {
        id,
        action: "power_off".into(),
        label: "Power off Mouse (clean Pi shutdown)".into(),
        rationale: "Mouse queued a clean Raspberry Pi shutdown — confirm to execute.".into(),
        fields: vec![("Reason".into(), reason.to_owned())],
        effects: vec![
            "Stops active motion, shows shutdown notice on OLED, and runs systemctl poweroff"
                .into(),
            "Wait ~10s until the Pi LED turns solid red before flipping the main switch".into(),
        ],
        detail: None,
        status: ProposalStatus::Pending,
        progress_phase: None,
        error: None,
        can_refresh: false,
        payload: json!({
            "endpoint": "/shutdown",
            "body": {
                "confirm": true,
                "reason": reason,
            },
        }),
    })
}

/// Build an operator confirmation card for a Mouse motion tool refused in
/// read-only mode (`reason == "motion_disabled"`).
pub fn build_mouse_motion_proposal(
    turn_id: &str,
    index: usize,
    tool_name: &str,
    args: &Value,
) -> Option<ProposalCard> {
    let id = format!("{turn_id}-motion-{index}");
    match tool_name {
        "step" => {
            let kind = args["kind"].as_str().unwrap_or("forward");
            let (label, detail, spec) = if kind == "pivot" {
                let deg = args["angle_deg"].as_f64().unwrap_or(0.0);
                (
                    format!("Step: pivot {deg:+.0}°"),
                    format!("{deg:+.1}°"),
                    format!("pivot:{deg:.1}"),
                )
            } else if kind == "reverse" {
                let dist = args["distance_m"].as_f64().unwrap_or(0.10);
                (
                    format!("Step: reverse {dist:.2} m"),
                    format!("{dist:.3} m"),
                    format!("reverse:{dist:.3}"),
                )
            } else {
                let dist = args["distance_m"].as_f64().unwrap_or(0.10);
                (
                    format!("Step: forward {dist:.2} m"),
                    format!("{dist:.3} m"),
                    format!("forward:{dist:.3}"),
                )
            };
            Some(ProposalCard {
                id,
                action: "step".into(),
                label,
                rationale: "Requested while Mouse chat is in Read-only mode.".into(),
                fields: vec![
                    ("Move".into(), kind.to_owned()),
                    ("Target".into(), detail),
                ],
                effects: vec![
                    format!("Sends POST /step {{\"move\":\"{spec}\"}} to live moused"),
                    "Blocked automatically by moused if tethered, charging, or obstructed".into(),
                ],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"endpoint": "/step", "body": {"move": spec}}),
            })
        }
        "drive_around" => {
            let mode = args["mode"].as_str().unwrap_or("cruise");
            let duration_s = args["duration_s"].as_f64().unwrap_or(20.0);
            let speed_mps = args["speed_mps"].as_f64().unwrap_or(0.16);
            let mut body = json!({
                "mode": mode,
                "duration_s": duration_s,
                "speed_mps": speed_mps,
            });
            let mut fields = vec![
                ("Mode".into(), mode.to_owned()),
                ("Duration".into(), format!("{duration_s:.0} s")),
                ("Speed".into(), format!("{speed_mps:.2} m/s")),
            ];
            if let Some(max_d) = args["max_distance_m"].as_f64() {
                body["max_distance_m"] = json!(max_d);
                fields.push(("Max distance".into(), format!("{max_d:.1} m")));
            }
            Some(ProposalCard {
                id,
                action: "drive_around".into(),
                label: format!("Drive around ({mode}, {duration_s:.0}s)"),
                rationale: "Requested while Mouse chat is in Read-only mode.".into(),
                fields,
                effects: vec![
                    "Sends POST /roam to live moused".into(),
                    "Reflex soft-wall and hard-stop protections stay active; STOP Rover halts immediately".into(),
                ],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"endpoint": "/roam", "body": body}),
            })
        }
        "move_path" | "navigate_to_viewpoint" | "goto" | "orbit_landmark" | "survey_from_here" => Some(ProposalCard {
            id,
            action: tool_name.to_owned(),
            label: format!("Proposed {tool_name}"),
            rationale: "Requested while Mouse chat is in Read-only mode. Switch header to Motion armed to allow multi-step autonomous navigation.".into(),
            fields: vec![(
                "Arguments".into(),
                truncate_chars(&args.to_string(), 240),
            )],
            effects: vec!["Requires live motion arming for full trajectory planning".into()],
            detail: None,
            status: ProposalStatus::Blocked,
            progress_phase: None,
            error: Some("Switch Read-only -> Motion armed in header to let Mouse plan and run full paths.".into()),
            can_refresh: false,
            payload: args.clone(),
        }),
        _ => None,
    }
}

fn build_pmttm_proposal(turn_id: &str, index: usize, val: &Value) -> Option<ProposalCard> {
    let action = val["action"].as_str()?;
    let rationale = val["rationale"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Requested while PMTTM chat is in Read-only mode.")
        .to_owned();
    let id = format!("{turn_id}-pmttm-{index}");
    match action {
        "inspect_bed" => {
            let target_z = val.get("target_z").and_then(Value::as_f64);
            let mut fields = vec![(
                "Mode".into(),
                "Zero-heat XY park (no extrusion, no Z probe)".into(),
            )];
            if let Some(z) = target_z {
                fields.push(("Target Z".into(), format!("{z:.1} mm")));
            }
            Some(ProposalCard {
                id,
                action: "pmttm_inspect_bed".into(),
                label: "Inspect bed (clear gantry view)".into(),
                rationale,
                fields,
                effects: vec![
                    "Arms pmttmd safety and sends POST /api/v1/inspect-bed".into(),
                    "Homes X/Y and parks rear-right without heating or recording a run".into(),
                ],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"action": "inspect_bed", "target_z": target_z}),
            })
        }
        "start_print" => {
            let path = val["path"].as_str()?;
            Some(ProposalCard {
                id,
                action: "pmttm_start_print".into(),
                label: format!("Start print: {path}"),
                rationale,
                fields: vec![
                    ("File".into(), path.to_owned()),
                    ("Bed clear".into(), "confirmed".into()),
                ],
                effects: vec![
                    "Arms pmttmd safety and starts print on CORE One+".into(),
                    "Automatically records telemetry, layer frames, and timelapse.mp4".into(),
                ],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"action": "start_print", "path": path, "bed_clear": true}),
            })
        }
        "pause_print" | "resume_print" | "stop_print" => {
            let endpoint = val["endpoint"].as_str()?;
            let label = match action {
                "pause_print" => "Pause active print",
                "resume_print" => "Resume paused print",
                _ => "Stop / cancel active print",
            };
            Some(ProposalCard {
                id,
                action: format!("pmttm_{action}"),
                label: label.into(),
                rationale,
                fields: vec![("Endpoint".into(), endpoint.to_owned())],
                effects: vec![format!("Sends POST {endpoint} to pmttmd")],
                detail: None,
                status: ProposalStatus::Pending,
                progress_phase: None,
                error: None,
                can_refresh: false,
                payload: json!({"action": action, "endpoint": endpoint}),
            })
        }
        _ => None,
    }
}

fn execute_pmttm_proposal(base_url: &str, card: &ProposalCard) -> Result<String, String> {
    let action = card.payload["action"]
        .as_str()
        .ok_or_else(|| "pmttm proposal missing action".to_owned())?;
    let (status, resp_body) = match action {
        "inspect_bed" => {
            let safety_body = json!({"armed": true});
            let (sc, sb) = http_post_json(
                base_url,
                "/api/v1/safety",
                Some(&safety_body),
                Duration::from_secs(10),
            )?;
            if !(200..300).contains(&sc) {
                return Err(format!(
                    "arm failed (HTTP {sc}): {}",
                    truncate_chars(&sb, 200)
                ));
            }
            let body = match card.payload.get("target_z").and_then(Value::as_f64) {
                Some(z) => json!({"target_z": z}),
                None => json!({}),
            };
            http_post_json(
                base_url,
                "/api/v1/inspect-bed",
                Some(&body),
                Duration::from_secs(15),
            )?
        }
        "start_print" => {
            let path = card.payload["path"]
                .as_str()
                .ok_or_else(|| "start_print missing path".to_owned())?;
            let safety_body = json!({"armed": true, "bed_clear": true});
            let (sc, sb) = http_post_json(
                base_url,
                "/api/v1/safety",
                Some(&safety_body),
                Duration::from_secs(10),
            )?;
            if !(200..300).contains(&sc) {
                return Err(format!(
                    "arm failed (HTTP {sc}): {}",
                    truncate_chars(&sb, 200)
                ));
            }
            let start_body = json!({"path": path, "bed_clear": true});
            http_post_json(
                base_url,
                "/api/v1/print/start",
                Some(&start_body),
                Duration::from_secs(15),
            )?
        }
        "pause_print" => {
            http_post_json(base_url, "/api/v1/job/pause", None, Duration::from_secs(10))?
        }
        "resume_print" => {
            let safety_body = json!({"armed": true});
            let _ = http_post_json(
                base_url,
                "/api/v1/safety",
                Some(&safety_body),
                Duration::from_secs(10),
            )?;
            http_post_json(
                base_url,
                "/api/v1/job/resume",
                None,
                Duration::from_secs(10),
            )?
        }
        "stop_print" => {
            http_post_json(base_url, "/api/v1/job/stop", None, Duration::from_secs(10))?
        }
        other => return Err(format!("unsupported pmttm action '{other}'")),
    };
    if (200..300).contains(&status) {
        let msg = serde_json::from_str::<Value>(&resp_body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("Completed (HTTP {status})"));
        Ok(msg)
    } else {
        let msg = serde_json::from_str::<Value>(&resp_body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| truncate_chars(&resp_body, 200));
        Err(format!("HTTP {status}: {msg}"))
    }
}

fn execute_mouse_proposal(base_url: &str, card: &ProposalCard) -> Result<String, String> {
    let endpoint = card.payload["endpoint"]
        .as_str()
        .ok_or_else(|| "proposal has no executable endpoint".to_owned())?;
    let body = card.payload.get("body");
    let (status, resp_body) = http_post_json(base_url, endpoint, body, Duration::from_secs(60))?;
    if (200..300).contains(&status) {
        if let Ok(val) = serde_json::from_str::<Value>(&resp_body) {
            if val["shutting_down"] == true
                && let Some(msg) = val["message"].as_str()
            {
                return Ok(msg.to_owned());
            }
            if let Some(reason) = val["stop_reason"].as_str() {
                return Ok(format!("Done ({reason})"));
            }
            if val["started"] == true || val["ok"] == true {
                return Ok(format!("Accepted (HTTP {status})"));
            }
        }
        Ok(format!("Completed (HTTP {status})"))
    } else {
        let msg = serde_json::from_str::<Value>(&resp_body)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned))
            .unwrap_or_else(|| truncate_chars(&resp_body, 200));
        Err(format!("HTTP {status}: {msg}"))
    }
}

/// Build an operator confirmation card for a confirm-gated Space Wars tool
/// (`app_control_disabled` or `training_mutation_requires_confirmation`).
pub fn build_spacewars_proposal(
    turn_id: &str,
    index: usize,
    tool_name: &str,
    val: &Value,
) -> Option<ProposalCard> {
    let category = val["category"].as_str()?;
    let cli_program = val["cli_program"].as_str()?;
    let cli_args = val["cli_args"].as_array()?;
    if cli_args.is_empty() || !cli_args.iter().all(Value::is_string) {
        return None;
    }
    let summary = val["summary"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(tool_name);
    let display_cmd = val["display_command"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let joined = cli_args
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            format!("{cli_program} {joined}")
        });
    let (action, rationale, effect_line) = match category {
        "training_mutation" => (
            "spacewars_training",
            "Training mutations require confirmation (toggle Training: Confirm -> Auto in header to run directly).",
            "Runs engine-agent queue mutation against the configured Space Wars trainer",
        ),
        "app_control" => (
            "spacewars_app",
            "Live Space Wars app control is Read-only (toggle App: Read-only -> Armed in header to run directly).",
            "Runs spacewars-cli against the configured Space Wars control socket",
        ),
        _ => return None,
    };
    let mut fields = vec![
        ("Tool".into(), tool_name.to_owned()),
        ("Command".into(), truncate_chars(&display_cmd, 240)),
    ];
    let mut effects = vec![effect_line.to_owned()];
    let mut label = summary.to_owned();
    let mut detail = (display_cmd.chars().count() > 240).then(|| display_cmd.clone());

    if tool_name == "spacewars_scene_cue"
        && let Some(cue_json) = extract_cli_flag_value(cli_args, "--json-input")
        && let Ok(parsed_cue) = serde_json::from_str::<Value>(cue_json)
    {
        let interrupt = parsed_cue
            .get("interrupt_speech")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        fields.push((
            "Speech".into(),
            if interrupt {
                "INTERRUPTS active & queued live speech".into()
            } else {
                "Preserves queued speech".into()
            },
        ));
        if interrupt && !label.contains("INTERRUPT SPEECH") {
            label = format!("{label} [INTERRUPT SPEECH]");
        }
        if let Some(cam_ttl) = parsed_cue.get("camera_ttl_ms").and_then(Value::as_u64) {
            fields.push(("Camera TTL".into(), format!("{cam_ttl}ms")));
        }
        if let Some(pad_ms) = parsed_cue.get("speech_pad_ms").and_then(Value::as_u64) {
            fields.push(("Speech Pad".into(), format!("{pad_ms}ms")));
        }
        if interrupt {
            effects.push("Interrupts active & queued live speech before applying beats".into());
        }
        for (idx, line) in describe_scene_cue_beats(&parsed_cue)
            .into_iter()
            .enumerate()
        {
            effects.push(format!("Beat {}: {line}", idx + 1));
        }
        if let Ok(pretty) = serde_json::to_string_pretty(&parsed_cue) {
            detail = Some(pretty);
        }
    }

    if let Some(remote) = val["training_remote"].as_str() {
        fields.push(("Trainer".into(), remote.to_owned()));
    }
    Some(ProposalCard {
        id: format!("{turn_id}-sw-{index}"),
        action: action.into(),
        label,
        rationale: rationale.into(),
        fields,
        effects,
        detail,
        status: ProposalStatus::Pending,
        progress_phase: None,
        error: None,
        can_refresh: false,
        payload: json!({
            "category": category,
            "tool": tool_name,
            "cli_program": cli_program,
            "cli_args": cli_args,
            "display_command": display_cmd,
        }),
    })
}

fn extract_cli_flag_value<'a>(cli_args: &'a [Value], flag: &str) -> Option<&'a str> {
    let prefix = format!("{flag}=");
    for (i, arg) in cli_args.iter().enumerate() {
        let Some(s) = arg.as_str() else {
            continue;
        };
        if s == flag {
            return cli_args.get(i + 1).and_then(Value::as_str);
        }
        if let Some(rest) = s.strip_prefix(&prefix) {
            return Some(rest);
        }
    }
    None
}

fn describe_scene_cue_beat(beat: &Value) -> String {
    let kind = beat
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    match kind {
        "trigger" => {
            let ev = beat.get("event").and_then(Value::as_str).unwrap_or("?");
            match beat.get("crow_count").and_then(Value::as_u64) {
                Some(n) => format!("trigger {ev} (crow_count={n})"),
                None => format!("trigger {ev}"),
            }
        }
        "direct" => {
            let actor = beat.get("actor").and_then(Value::as_str).unwrap_or("?");
            let dir = beat
                .get("goal")
                .and_then(|g| g.get("directive"))
                .and_then(Value::as_str)
                .or_else(|| beat.get("directive").and_then(Value::as_str))
                .unwrap_or("?");
            format!("direct {actor} -> {dir}")
        }
        "say" => {
            let actor = beat.get("actor").and_then(Value::as_str).unwrap_or("?");
            let text = beat.get("text").and_then(Value::as_str).unwrap_or("");
            match beat.get("voice").and_then(Value::as_str) {
                Some(v) => format!("say {actor} [voice={v}]: \"{text}\""),
                None => format!("say {actor}: \"{text}\""),
            }
        }
        "caption" => {
            let text = beat.get("text").and_then(Value::as_str).unwrap_or("");
            match beat.get("voice").and_then(Value::as_str) {
                Some(v) => format!("caption [voice={v}]: \"{text}\""),
                None => format!("caption: \"{text}\""),
            }
        }
        "sfx" => {
            let sound = beat.get("sound").and_then(Value::as_str).unwrap_or("?");
            format!("sfx {sound}")
        }
        "camera" => {
            let mode = beat.get("mode").and_then(Value::as_str).unwrap_or("auto");
            format!("camera {mode}")
        }
        "brain" => {
            let actor = beat.get("actor").and_then(Value::as_str).unwrap_or("?");
            let brain = beat.get("brain").and_then(Value::as_str).unwrap_or("?");
            format!("brain {actor} = {brain}")
        }
        "clear" => match beat.get("actor").and_then(Value::as_str) {
            Some(a) => format!("clear {a}"),
            None => "clear all leases".into(),
        },
        "parallel" => {
            let inner: Vec<String> = beat
                .get("beats")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(describe_scene_cue_beat).collect())
                .unwrap_or_default();
            format!("parallel [{}]", inner.join("; "))
        }
        other => format!("{other} ({})", beat),
    }
}

fn describe_scene_cue_beats(cue: &Value) -> Vec<String> {
    if let Some(beat) = cue.get("beat").filter(|v| v.is_object()) {
        return vec![describe_scene_cue_beat(beat)];
    }
    if let Some(beats) = cue.get("beats").and_then(Value::as_array) {
        return beats.iter().map(describe_scene_cue_beat).collect();
    }
    Vec::new()
}

fn resolve_spacewars_helper_bin(explicit: Option<&Path>, env_var: &str, name: &str) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(env_path) = std::env::var_os(env_var) {
        let path = PathBuf::from(env_path);
        if path.is_file() {
            return path;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let installed = PathBuf::from(home).join(".local/bin").join(name);
        if installed.is_file() {
            return installed;
        }
    }
    PathBuf::from(name)
}

#[cfg(target_os = "linux")]
fn resolve_ui_stage_supervisor_bin(playtime_chat_bin: &Path) -> Result<PathBuf, String> {
    if let Some(env_bin) = std::env::var_os("PLAYTIME_STAGE_SUPERVISOR_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(dir) = playtime_chat_bin.parent() {
        let sibling = dir.join("playtime-stage-supervisor");
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for cand in [
            dir.join("playtime-stage-supervisor"),
            dir.parent()
                .map(|p| p.join("playtime-stage-supervisor"))
                .unwrap_or_default(),
        ] {
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join("playtime-stage-supervisor");
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    Err(
        "cannot locate `playtime-stage-supervisor` binary required for supervised confirmed commands"
            .into(),
    )
}

#[cfg(target_os = "linux")]
fn run_supervised_ui_command_linux(
    supervisor_bin: &Path,
    bin: &Path,
    argv: &[String],
    timeout: Duration,
    session_fence: &Arc<AtomicUsize>,
) -> Result<(Option<i32>, String, String), String> {
    use std::os::unix::net::UnixListener;

    // Pre-establish wait-only reaper BEFORE admitting any subprocess (B3/B4).
    ensure_ui_reaper_started()?;

    let root = std::env::temp_dir().join(format!(
        "pt-ui-{}",
        &new_unique_id("c").replace('-', "")[..16.min(new_unique_id("c").len())]
    ));
    ensure_private_dir(&root).map_err(|e| format!("failed creating private dir: {e}"))?;
    let tmp_dir = root.join("t");
    if let Err(e) = ensure_private_dir(&tmp_dir) {
        let _ = fs::remove_dir_all(&root);
        return Err(format!("failed creating supervisor temp dir: {e}"));
    }
    let sock_path = root.join("c.sock");
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            let _ = fs::remove_dir_all(&root);
            return Err(format!("failed binding supervisor control socket: {e}"));
        }
    };
    let _ = listener.set_nonblocking(true);

    // B4: Acquire session fence BEFORE spawning so overlapping turns/proposals
    // are blocked for the entire lifetime until confirmed ECHILD cleanup.
    session_fence.fetch_add(1, Ordering::AcqRel);

    let mut cmd = Command::new(supervisor_bin);
    cmd.arg("--control-sock")
        .arg(&sock_path)
        .arg("--tmp-dir")
        .arg(&tmp_dir)
        .arg("--")
        .arg(bin)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut sup = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            session_fence.fetch_sub(1, Ordering::AcqRel);
            let _ = fs::remove_dir_all(&root);
            return Err(format!("failed to spawn {}: {e}", supervisor_bin.display()));
        }
    };

    let out_rx = spawn_bounded_pipe_reader(sup.stdout.take(), 32 * 1024);
    let err_rx = spawn_bounded_pipe_reader(sup.stderr.take(), 16 * 1024);

    let deadline = Instant::now() + timeout;
    let handshake_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    let mut control = loop {
        match listener.accept() {
            Ok((stream, _)) => break Some(stream),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= handshake_deadline {
                    break None;
                }
                if matches!(sup.try_wait(), Ok(Some(_))) {
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };
    drop(listener);

    let mut saw_ready = false;
    let mut spawn_err: Option<String> = None;
    let mut confirmed_cleaned: Option<bool> = None;
    let mut leader_exit_code: Option<i32> = None;
    let mut timed_out = false;
    let mut ctrl_buf = Vec::new();

    if let Some(ref mut stream) = control {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
        let mut chunk = [0u8; 1024];
        let mut sent_terminate = false;
        let mut teardown_deadline: Option<Instant> = None;
        loop {
            if !sent_terminate && Instant::now() >= deadline {
                timed_out = true;
                sent_terminate = true;
                teardown_deadline = Some(Instant::now() + Duration::from_secs(3));
                if stream.write_all(b"terminate\n").is_err() {
                    // Drop stream below to signal EOF escalation.
                    break;
                }
            }
            if let Some(td) = teardown_deadline
                && Instant::now() >= td
            {
                break;
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    ctrl_buf.extend_from_slice(&chunk[..n]);
                    if ctrl_buf.len() > 64 * 1024 {
                        break;
                    }
                    while let Some(pos) = ctrl_buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = ctrl_buf.drain(..=pos).collect();
                        let line = String::from_utf8_lossy(&line_bytes);
                        if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
                            match val.get("event").and_then(Value::as_str) {
                                Some("ready") => saw_ready = true,
                                Some("spawn_error") => {
                                    spawn_err = Some(
                                        val.get("error")
                                            .and_then(Value::as_str)
                                            .unwrap_or("supervisor failed to spawn command")
                                            .to_owned(),
                                    );
                                }
                                Some("cleaned") => {
                                    confirmed_cleaned = Some(
                                        val.get("confirmed")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false),
                                    );
                                    leader_exit_code = val
                                        .get("exit_code")
                                        .and_then(Value::as_i64)
                                        .and_then(|c| i32::try_from(c).ok());
                                }
                                _ => {}
                            }
                        }
                    }
                    if confirmed_cleaned.is_some() || spawn_err.is_some() {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
    }
    // Always close control socket before reaping supervisor so any stalled
    // supervisor immediately receives EOF and escalates to SIGKILL + ECHILD.
    drop(control);

    let reap_deadline = Instant::now() + Duration::from_secs(3);
    let mut sup_exit_code: Option<i32> = None;
    let mut sup_reaped = false;
    while Instant::now() < reap_deadline {
        match sup.try_wait() {
            Ok(Some(st)) => {
                sup_exit_code = st.code();
                sup_reaped = true;
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(15)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                // Non-retryable wait error (ownership uncertain): NEVER treat as reaped!
                break;
            }
        }
    }

    let clean_pre_spawn =
        !saw_ready && confirmed_cleaned.is_none() && sup_reaped && sup_exit_code == Some(3);
    let clean_confirmed = confirmed_cleaned == Some(true) && sup_reaped && sup_exit_code == Some(0);

    if clean_pre_spawn || clean_confirmed {
        let _ = fs::remove_dir_all(&root);
        session_fence.fetch_sub(1, Ordering::AcqRel);
    } else if sup_reaped {
        // Supervisor exited non-zero/unconfirmed: leave `root` cleanup only if
        // supervisor actually exited; keep session fence released ONLY if
        // supervisor confirmed exit 0/3 (keep fence elevated on uncertain cleanup!).
        let _ = fs::remove_dir_all(&root);
    } else {
        // Still running or wait error: transfer already-elevated fence to the
        // wait-only reaper so session stays fenced until supervisor exits!
        handoff_already_fenced_ui_child(sup, Arc::clone(session_fence));
    }

    let stdout_txt = String::from_utf8_lossy(
        &out_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap_or_default(),
    )
    .trim()
    .to_owned();
    let stderr_txt = String::from_utf8_lossy(
        &err_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap_or_default(),
    )
    .trim()
    .to_owned();

    if let Some(err) = spawn_err {
        return Err(err);
    }
    if timed_out {
        return if clean_confirmed {
            Err(format!(
                "confirmed command timed out after {}s",
                timeout.as_secs()
            ))
        } else {
            Err(format!(
                "confirmed command timed out after {}s (cleanup confirmation unresolved)",
                timeout.as_secs()
            ))
        };
    }
    if !clean_confirmed {
        return Err(format!(
            "confirmed command supervision did not confirm clean teardown (exit={sup_exit_code:?})"
        ));
    }
    Ok((leader_exit_code, stdout_txt, stderr_txt))
}

fn execute_spacewars_proposal(
    playtime_chat_bin: &Path,
    cfg: &SpacewarsRunnerConfig,
    card: &ProposalCard,
    session_fence: &Arc<AtomicUsize>,
) -> Result<String, String> {
    execute_spacewars_proposal_with_timeout(
        playtime_chat_bin,
        cfg,
        card,
        session_fence,
        Duration::from_secs(30),
        None,
    )
}

fn execute_spacewars_proposal_with_timeout(
    playtime_chat_bin: &Path,
    cfg: &SpacewarsRunnerConfig,
    card: &ProposalCard,
    session_fence: &Arc<AtomicUsize>,
    timeout: Duration,
    explicit_supervisor_bin: Option<&Path>,
) -> Result<String, String> {
    let cli_program = card.payload["cli_program"]
        .as_str()
        .ok_or_else(|| "proposal missing cli_program".to_owned())?;
    let raw_args: Vec<String> = card.payload["cli_args"]
        .as_array()
        .ok_or_else(|| "proposal missing cli_args".to_owned())?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| "proposal cli_args must be strings".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if raw_args.is_empty() {
        return Err("proposal cli_args cannot be empty".into());
    }

    let (bin, argv) = match (card.action.as_str(), cli_program) {
        ("spacewars_app", "spacewars-cli") => {
            if !matches!(
                raw_args[0].as_str(),
                "ui" | "clock" | "host" | "input" | "scene"
            ) {
                return Err(format!(
                    "disallowed spacewars-cli subcommand in proposal: {}",
                    raw_args[0]
                ));
            }
            let bin = resolve_spacewars_helper_bin(
                cfg.spacewars_cli.as_deref(),
                "SPACEWARS_CLI_BIN",
                "spacewars-cli",
            );
            let sock = cfg
                .socket
                .clone()
                .or_else(|| std::env::var_os("SPACEWARS_CONTROL_SOCKET").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("/tmp/spacewars-control.sock"));
            let mut argv = vec!["--socket".into(), sock.display().to_string()];
            argv.extend(raw_args);
            (bin, argv)
        }
        ("spacewars_training", "engine-agent") => {
            if raw_args[0] != "queue" {
                return Err(format!(
                    "disallowed engine-agent subcommand in proposal: {}",
                    raw_args[0]
                ));
            }
            let bin = resolve_spacewars_helper_bin(
                cfg.engine_agent.as_deref(),
                "SPACEWARS_ENGINE_AGENT_BIN",
                "engine-agent",
            );
            let mut argv = raw_args;
            let remote = cfg.training_remote.clone().or_else(|| {
                std::env::var("SPACEWARS_TRAINING_REMOTE")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
            if let Some(remote) = remote {
                let insert_at = argv.len().min(2);
                argv.insert(insert_at, remote);
                argv.insert(insert_at, "--remote".into());
            }
            (bin, argv)
        }
        _ => {
            return Err(format!(
                "invalid Space Wars proposal target ({} / {cli_program})",
                card.action
            ));
        }
    };

    #[cfg(target_os = "linux")]
    let (exit_code, stdout_txt, stderr_txt) = {
        let sup_bin = match explicit_supervisor_bin {
            Some(p) => p.to_path_buf(),
            None => resolve_ui_stage_supervisor_bin(playtime_chat_bin)?,
        };
        run_supervised_ui_command_linux(&sup_bin, &bin, &argv, timeout, session_fence)?
    };
    #[cfg(not(target_os = "linux"))]
    let (exit_code, stdout_txt, stderr_txt) = {
        let _ = (playtime_chat_bin, explicit_supervisor_bin);
        ensure_ui_reaper_started()?;
        session_fence.fetch_add(1, Ordering::AcqRel);
        let mut child = match Command::new(&bin)
            .args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                session_fence.fetch_sub(1, Ordering::AcqRel);
                return Err(format!("failed to spawn {}: {e}", bin.display()));
            }
        };
        let pgid = rustix::process::Pid::from_raw(child.id() as i32);
        let out_rx = spawn_bounded_pipe_reader(child.stdout.take(), 32 * 1024);
        let err_rx = spawn_bounded_pipe_reader(child.stderr.take(), 16 * 1024);
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => {
                    session_fence.fetch_sub(1, Ordering::AcqRel);
                    break st;
                }
                Ok(None) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    // Leave session_fence elevated on ownership uncertainty (B3/B4).
                    return Err(format!("wait error (ownership uncertain): {err}"));
                }
            }
            if Instant::now() >= deadline {
                let _ = pgid;
                let _ = child.kill();
                match child.wait() {
                    Ok(_) => session_fence.fetch_sub(1, Ordering::AcqRel),
                    Err(_) => {}
                }
                return Err(format!(
                    "confirmed command timed out after {}s",
                    timeout.as_secs()
                ));
            }
            thread::sleep(Duration::from_millis(25));
        };
        let out = String::from_utf8_lossy(
            &out_rx
                .recv_timeout(Duration::from_millis(200))
                .unwrap_or_default(),
        )
        .trim()
        .to_owned();
        let err = String::from_utf8_lossy(
            &err_rx
                .recv_timeout(Duration::from_millis(200))
                .unwrap_or_default(),
        )
        .trim()
        .to_owned();
        (status.code(), out, err)
    };
    if exit_code == Some(0) {
        let summary = stdout_txt
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| truncate_chars(l.trim(), 160))
            .unwrap_or_else(|| "Completed".into());
        Ok(summary)
    } else {
        let detail = if !stderr_txt.is_empty() {
            truncate_chars(&stderr_txt, 240)
        } else if !stdout_txt.is_empty() {
            truncate_chars(&stdout_txt, 240)
        } else {
            format!("{} exited with status {:?}", bin.display(), exit_code)
        };
        Err(detail)
    }
}

fn read_bound_preset_notes_path(preset: ChatPreset, playtime_dir: &Path) -> Option<PathBuf> {
    let filename = match preset {
        ChatPreset::Mouse => "mouse-execution.json",
        ChatPreset::Spacewars => "spacewars-execution.json",
        _ => return None,
    };
    let bytes = fs::read(playtime_dir.join(filename)).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.get("notes_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn resolve_preset_notes_path(
    preset: ChatPreset,
    session_dir: &Path,
    playtime_dir: &Path,
    recover_src: Option<&Path>,
) -> PathBuf {
    let default_name = match preset {
        ChatPreset::Spacewars => "spacewars-notes.md",
        _ => "mouse-notes.md",
    };
    read_bound_preset_notes_path(preset, playtime_dir)
        .or_else(|| recover_src.and_then(|src| read_bound_preset_notes_path(preset, src)))
        .unwrap_or_else(|| session_dir.join(default_name))
}

fn append_preset_args(
    cmd: &mut Command,
    cfg: &RunnerConfig,
    motion_mode: MotionMode,
    spacewars_authority: SpacewarsAuthority,
    notes_path: &Path,
    memory_path: Option<&Path>,
) {
    match cfg.preset {
        ChatPreset::Mouse => {
            if let Some(ref url) = cfg.mouse.url {
                cmd.arg("--mouse-url").arg(url);
            } else if cfg.mouse.sim {
                cmd.arg("--mouse-sim");
                if cfg.mouse.sim_unplugged {
                    cmd.arg("--mouse-sim-unplugged");
                }
                if cfg.mouse.sim_fixed_camera {
                    cmd.arg("--mouse-sim-fixed-camera");
                }
            }
            cmd.arg("--notes-file").arg(notes_path);
            if let Some(mem_path) = memory_path {
                cmd.arg("--memory-file").arg(mem_path);
            }
            if let Some(ref arena_cam) = cfg.mouse.arena_cam {
                cmd.arg("--arena-cam").arg(arena_cam);
            }
            if motion_mode == MotionMode::Armed {
                cmd.arg("--allow-motion");
            }
        }
        ChatPreset::Pmttm => {
            cmd.arg("--notes-file").arg(notes_path);
            if motion_mode == MotionMode::Armed {
                cmd.arg("--allow-print");
            }
        }
        ChatPreset::Spacewars => {
            if cfg.spacewars.sim {
                cmd.arg("--spacewars-sim");
            } else {
                if let Some(ref socket) = cfg.spacewars.socket {
                    cmd.arg("--spacewars-socket").arg(socket);
                }
                if let Some(ref remote) = cfg.spacewars.training_remote {
                    cmd.arg("--training-remote").arg(remote);
                }
                if let Some(ref bin) = cfg.spacewars.spacewars_cli {
                    cmd.arg("--spacewars-cli").arg(bin);
                }
                if let Some(ref bin) = cfg.spacewars.engine_agent {
                    cmd.arg("--engine-agent").arg(bin);
                }
                if let Some(ref bin) = cfg.spacewars.engine_client {
                    cmd.arg("--engine-client").arg(bin);
                }
                if let Some(ref dir) = cfg.spacewars.film_dir {
                    cmd.arg("--spacewars-film-dir").arg(dir);
                }
            }
            cmd.arg("--notes-file").arg(notes_path);
            if spacewars_authority.app_control {
                cmd.arg("--allow-app-control");
            }
            if spacewars_authority.training_mutations {
                cmd.arg("--allow-training-mutations");
            }
        }
        _ => {}
    }
}

fn append_scratch_args(cmd: &mut Command, cfg: &RunnerConfig, session_dir: &Path) {
    if cfg.preset == ChatPreset::Mouse {
        return;
    }
    let has_scratch = cfg.extra_args.iter().any(|a| a == "--scratchpad");
    let has_dir = cfg
        .extra_args
        .iter()
        .any(|a| a == "--scratch-dir" || a.starts_with("--scratch-dir="));
    if has_scratch && !has_dir {
        cmd.arg("--scratch-dir").arg(session_dir.join("scratchpad"));
    }
}

fn collect_scratch_entries(dir: &Path) -> Vec<ScratchFileView> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<ScratchFileView>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let rel = if prefix.is_empty() {
                name_str.to_owned()
            } else {
                format!("{prefix}/{name_str}")
            };
            if meta.file_type().is_dir() {
                walk(&path, &rel, out);
            } else if meta.file_type().is_file() {
                out.push(ScratchFileView {
                    path: rel,
                    bytes: meta.len(),
                });
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn read_scratch_preview(work_dir: &Path, rel: &str) -> String {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return "Invalid scratch file path.".into();
    }
    let mut cur = work_dir.to_path_buf();
    for seg in rel.split('/') {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if !meta.file_type().is_symlink() => {}
            _ => return "File unavailable.".into(),
        }
    }
    const MAX_PREVIEW: usize = 16 * 1024;
    let Ok(mut file) = fs::File::open(&cur) else {
        return "Unable to open file.".into();
    };
    let mut buf = Vec::new();
    if std::io::Read::by_ref(&mut file)
        .take((MAX_PREVIEW + 1) as u64)
        .read_to_end(&mut buf)
        .is_err()
    {
        return "Unable to read file.".into();
    }
    let truncated = buf.len() > MAX_PREVIEW;
    if truncated {
        buf.truncate(MAX_PREVIEW);
    }
    match String::from_utf8(buf) {
        Ok(mut text) => {
            if truncated {
                text.push_str("\n… (truncated at 16 KiB)");
            }
            text
        }
        Err(err) => format!("Binary file ({} B previewed).", err.into_bytes().len()),
    }
}

fn clear_scratch_work_dir(work_dir: &Path) -> io::Result<()> {
    if !work_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(work_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn find_recovered_session_dir(stderr: &str, staging_dir: &Path) -> Option<PathBuf> {
    for line in stderr.lines() {
        if let Some(rest) = line.trim().strip_prefix("Session:") {
            let p = PathBuf::from(rest.trim());
            if p.join("config.json").is_file() {
                return Some(p);
            }
        }
    }
    let entries = fs::read_dir(staging_dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join("config.json").is_file() {
            return Some(p);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn recover_playtime_session(
    cfg: &RunnerConfig,
    resolved: &ResolvedEndpoint,
    motion_mode: MotionMode,
    spacewars_authority: SpacewarsAuthority,
    session_dir: &Path,
    src_dir: &Path,
    dest_dir: &Path,
    notes_path: &Path,
    memory_path: Option<&Path>,
    cancel: &Arc<AtomicBool>,
    session_fence: &Arc<AtomicUsize>,
) -> Result<(), String> {
    // B3: Use a unique staging directory per recovery attempt so a new recovery
    // never deletes an earlier unresolved child's directory.
    let staging_dir = session_dir.join(format!("recover-staging-{}", new_unique_id("stg")));
    ensure_private_dir(&staging_dir)
        .map_err(|e| format!("failed to prepare recovery staging dir: {e}"))?;
    if let Err(err) = ensure_ui_reaper_started() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }

    let mut cmd = Command::new(&cfg.playtime_chat_bin);
    cmd.arg("--preset")
        .arg(cfg.preset.cli_name())
        .arg("--endpoint")
        .arg(&resolved.endpoint)
        .arg("--model-lock")
        .arg(&resolved.model_lock)
        .arg("--workspace")
        .arg(&cfg.workspace)
        .arg("--state-dir")
        .arg(&staging_dir)
        .arg("--recover-interrupted")
        .arg(src_dir)
        .arg("--acknowledge-uncertain-tools");
    append_preset_args(
        &mut cmd,
        cfg,
        motion_mode,
        spacewars_authority,
        notes_path,
        memory_path,
    );
    append_scratch_args(&mut cmd, cfg, session_dir);
    for extra in &cfg.extra_args {
        cmd.arg(extra);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);

    #[cfg(target_os = "linux")]
    if let Err(err) = preflight_linux_pidfd() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!(
            "recovery process-supervision preflight failed: {err}"
        ));
    }
    let mut child = cmd.spawn().map_err(|err| {
        let _ = fs::remove_dir_all(&staging_dir);
        format!(
            "Failed to spawn {} for session recovery: {err}",
            cfg.playtime_chat_bin.display()
        )
    })?;
    #[cfg(target_os = "linux")]
    let child_pidfd = match open_verified_child_pidfd(&child) {
        Ok(fd) => fd,
        Err(err) => {
            // B1.4c: Retain unresolved ownership and preserve `staging_dir`
            // because the child may still be writing inside it.
            handoff_unresolved_ui_child(child, Some(Arc::clone(session_fence)));
            return Err(format!("failed verifying recovery child pidfd: {err}"));
        }
    };
    #[cfg(not(target_os = "linux"))]
    let pgid = rustix::process::Pid::from_raw(child.id() as i32);
    let stderr_rx = spawn_bounded_pipe_reader(child.stderr.take(), MAX_STDERR_BYTES);

    let mut sent_term: Option<Instant> = None;
    let mut cancel_deadline: Option<Instant> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                // B3: Ownership uncertain — elevate session fence fail-closed and
                // preserve `staging_dir` instead of deleting under child.
                session_fence.fetch_add(1, Ordering::AcqRel);
                return Err(format!("recovery wait failed: {err}"));
            }
        }
        if cancel.load(Ordering::Acquire) {
            let bound =
                *cancel_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(6));
            #[cfg(target_os = "linux")]
            match sent_term {
                None => {
                    if let Err(err) =
                        signal_verified_child_pidfd(&child_pidfd, rustix::process::Signal::TERM)
                    {
                        handoff_unresolved_ui_child(child, Some(Arc::clone(session_fence)));
                        return Err(format!("recovery cancel signal failed: {err}"));
                    }
                    sent_term = Some(Instant::now());
                }
                Some(t) if t.elapsed() >= Duration::from_secs(3) => {
                    if let Err(err) =
                        signal_verified_child_pidfd(&child_pidfd, rustix::process::Signal::KILL)
                    {
                        handoff_unresolved_ui_child(child, Some(Arc::clone(session_fence)));
                        return Err(format!("recovery cancel kill signal failed: {err}"));
                    }
                    sent_term = Some(Instant::now() + Duration::from_secs(60));
                }
                _ => {}
            }
            #[cfg(not(target_os = "linux"))]
            if let Some(pid) = pgid {
                match sent_term {
                    None => {
                        let _ =
                            rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
                        sent_term = Some(Instant::now());
                    }
                    Some(t) if t.elapsed() >= Duration::from_secs(3) => {
                        let _ =
                            rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                        sent_term = Some(Instant::now() + Duration::from_secs(60));
                    }
                    _ => {}
                }
            }
            if Instant::now() >= bound {
                // B1.4c: Preserve `staging_dir` and session fence until child exits.
                handoff_unresolved_ui_child(child, Some(Arc::clone(session_fence)));
                return Err(
                    "Session recovery cancelled (cleanup confirmation timed out).".to_owned(),
                );
            }
        }
        thread::sleep(Duration::from_millis(25));
    };

    let stderr_bytes = stderr_rx
        .recv_timeout(Duration::from_millis(200))
        .unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err("Session recovery cancelled.".to_owned());
    }
    if !status.success() {
        let _ = fs::remove_dir_all(&staging_dir);
        let detail = if stderr_text.is_empty() {
            format!("playtime-chat recovery exited with {status}")
        } else {
            stderr_text
        };
        return Err(detail);
    }

    let Some(recovered_dir) = find_recovered_session_dir(&stderr_text, &staging_dir) else {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(
            "Session recovery completed without producing a recovered session directory."
                .to_owned(),
        );
    };
    if dest_dir.exists() {
        let _ = fs::remove_dir_all(dest_dir);
    }
    fs::rename(&recovered_dir, dest_dir).map_err(|e| {
        let _ = fs::remove_dir_all(&staging_dir);
        format!("failed to finalize recovered session directory: {e}")
    })?;
    let _ = fs::remove_dir_all(&staging_dir);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_playtime_chat_turn(
    cfg: RunnerConfig,
    resolved: ResolvedEndpoint,
    session_id: String,
    meta: SessionMeta,
    motion_mode: MotionMode,
    spacewars_authority: SpacewarsAuthority,
    session_dir: PathBuf,
    turn_path: PathBuf,
    initial_turn: ChatTurn,
    wire_prompt: String,
    memory_path: Option<PathBuf>,
    injected_memory_sig: Option<String>,
    cancel: Arc<AtomicBool>,
    session_fence: Arc<AtomicUsize>,
    tx: Sender<WorkerMsg>,
    ctx: egui::Context,
) {
    let started_at = Instant::now();
    let playtime_session_dir = session_dir.join(&meta.playtime_dir);
    let playtime_state_dir = session_dir.join("playtime-state");
    let _ = ensure_private_dir(&playtime_state_dir);
    let recover_src = meta
        .recover_from_playtime_dir
        .as_deref()
        .map(|src| session_dir.join(src));
    let notes_path = resolve_preset_notes_path(
        cfg.preset,
        &session_dir,
        &playtime_session_dir,
        recover_src.as_deref(),
    );

    // `playtime-chat --recover-interrupted` cannot be combined with `--session` or
    // `--prompt`, so fork the interrupted session first, then run the new turn.
    if let Some(ref src_dir) = recover_src
        && !playtime_session_dir.join("config.json").is_file()
    {
        let _ = tx.send(WorkerMsg::TurnEvent(ChatEvent::TurnUpdated {
            session_id: session_id.clone(),
            turn: initial_turn.clone(),
            live_status: Some("Recovering interrupted session…".into()),
            context: None,
        }));
        ctx.request_repaint();
        if let Err(err) = recover_playtime_session(
            &cfg,
            &resolved,
            motion_mode,
            spacewars_authority,
            &session_dir,
            src_dir,
            &playtime_session_dir,
            &notes_path,
            memory_path.as_deref(),
            &cancel,
            &session_fence,
        ) {
            let mut failed = initial_turn;
            failed.status = if cancel.load(Ordering::Acquire) {
                TurnStatus::Stopped
            } else {
                TurnStatus::Failed
            };
            failed.needs_recovery = true;
            failed.finished_at = Some(now_rfc3339());
            failed.error = Some(err);
            let _ = write_atomic_private(
                &turn_path,
                &serde_json::to_vec_pretty(&failed).unwrap_or_default(),
            );
            let _ = tx.send(WorkerMsg::TurnDone {
                session_id,
                turn: failed,
                context: None,
                forked_ready: false,
                injected_memory_sig: None,
            });
            ctx.request_repaint();
            return;
        }
    }

    let mut cmd = Command::new(&cfg.playtime_chat_bin);
    cmd.arg("--preset")
        .arg(cfg.preset.cli_name())
        .arg("--endpoint")
        .arg(&resolved.endpoint)
        .arg("--model-lock")
        .arg(&resolved.model_lock)
        .arg("--workspace")
        .arg(&cfg.workspace)
        .arg("--state-dir")
        .arg(&playtime_state_dir)
        .arg("--session")
        .arg(&playtime_session_dir)
        .arg("--prompt")
        .arg(&wire_prompt)
        .arg("--json");

    append_preset_args(
        &mut cmd,
        &cfg,
        motion_mode,
        spacewars_authority,
        &notes_path,
        memory_path.as_deref(),
    );
    append_scratch_args(&mut cmd, &cfg, &session_dir);

    for extra in &cfg.extra_args {
        cmd.arg(extra);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    if let Err(err) = ensure_ui_reaper_started() {
        let mut failed = initial_turn;
        failed.status = TurnStatus::Failed;
        failed.finished_at = Some(now_rfc3339());
        failed.error = Some(err);
        let _ = write_atomic_private(
            &turn_path,
            &serde_json::to_vec_pretty(&failed).unwrap_or_default(),
        );
        let _ = tx.send(WorkerMsg::TurnDone {
            session_id,
            turn: failed,
            context: None,
            forked_ready: false,
            injected_memory_sig: None,
        });
        ctx.request_repaint();
        return;
    }

    #[cfg(target_os = "linux")]
    if let Err(err) = preflight_linux_pidfd() {
        let mut failed = initial_turn;
        failed.status = TurnStatus::Failed;
        failed.finished_at = Some(now_rfc3339());
        failed.error = Some(format!("Process supervision preflight failed: {err}"));
        let _ = write_atomic_private(
            &turn_path,
            &serde_json::to_vec_pretty(&failed).unwrap_or_default(),
        );
        let _ = tx.send(WorkerMsg::TurnDone {
            session_id,
            turn: failed,
            context: None,
            forked_ready: false,
            injected_memory_sig: None,
        });
        ctx.request_repaint();
        return;
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let mut failed = initial_turn;
            failed.status = TurnStatus::Failed;
            failed.finished_at = Some(now_rfc3339());
            failed.error = Some(format!(
                "Failed to spawn {}: {err}",
                cfg.playtime_chat_bin.display()
            ));
            let _ = write_atomic_private(
                &turn_path,
                &serde_json::to_vec_pretty(&failed).unwrap_or_default(),
            );
            let _ = tx.send(WorkerMsg::TurnDone {
                session_id,
                turn: failed,
                context: None,
                forked_ready: false,
                injected_memory_sig: None,
            });
            ctx.request_repaint();
            return;
        }
    };

    #[cfg(target_os = "linux")]
    let child_pidfd = match open_verified_child_pidfd(&child) {
        Ok(fd) => Arc::new(fd),
        Err(err) => {
            // B1.4c: Keep session fence closed until child exits and require recovery.
            handoff_unresolved_ui_child(child, Some(Arc::clone(&session_fence)));
            let mut failed = initial_turn;
            failed.status = TurnStatus::Failed;
            failed.needs_recovery = true;
            failed.finished_at = Some(now_rfc3339());
            failed.error = Some(format!("Failed verifying chat child pidfd: {err}"));
            let _ = write_atomic_private(
                &turn_path,
                &serde_json::to_vec_pretty(&failed).unwrap_or_default(),
            );
            let _ = tx.send(WorkerMsg::TurnDone {
                session_id,
                turn: failed,
                context: None,
                forked_ready: false,
                injected_memory_sig: None,
            });
            ctx.request_repaint();
            return;
        }
    };
    #[cfg(not(target_os = "linux"))]
    let pgid = rustix::process::Pid::from_raw(child.id() as i32);
    let stdout_stop = Arc::new(AtomicBool::new(false));
    let stdout_rx = spawn_bounded_line_reader(
        child.stdout.take(),
        MAX_LINE_BYTES,
        Arc::clone(&stdout_stop),
    );
    let stderr_rx = spawn_bounded_pipe_reader(child.stderr.take(), MAX_STDERR_BYTES);

    // Signal strictly via kernel-verified `waitid(P_PIDFD, EXITED|NOHANG|NOWAIT)`
    // + `pidfd_send_signal` (zero raw numeric PGID broadcasts, immune to PGID
    // reuse even under inherited `SIGCHLD=SIG_IGN`).
    #[cfg(target_os = "linux")]
    let watch_pidfd = Arc::clone(&child_pidfd);
    let done_flag = Arc::new(AtomicBool::new(false));
    let watch_done = Arc::clone(&done_flag);
    let watch_cancel = Arc::clone(&cancel);
    let watch_err: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let watch_err_tx = Arc::clone(&watch_err);
    let watcher = thread::spawn(move || {
        let mut sent_term: Option<Instant> = None;
        while !watch_done.load(Ordering::Acquire) {
            if watch_cancel.load(Ordering::Acquire) {
                #[cfg(target_os = "linux")]
                match sent_term {
                    None => match signal_verified_child_pidfd(
                        &watch_pidfd,
                        rustix::process::Signal::TERM,
                    ) {
                        Ok(PidfdSignalOutcome::Signaled) => sent_term = Some(Instant::now()),
                        Ok(PidfdSignalOutcome::NotLive) => break,
                        Err(err) => {
                            *watch_err_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                            break;
                        }
                    },
                    Some(at) if at.elapsed() >= Duration::from_secs(5) => {
                        if let Err(err) =
                            signal_verified_child_pidfd(&watch_pidfd, rustix::process::Signal::KILL)
                        {
                            *watch_err_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                        }
                        break;
                    }
                    _ => {}
                }
                #[cfg(not(target_os = "linux"))]
                if let Some(pid) = pgid {
                    match sent_term {
                        None => {
                            let _ = rustix::process::kill_process_group(
                                pid,
                                rustix::process::Signal::TERM,
                            );
                            sent_term = Some(Instant::now());
                        }
                        Some(at) if at.elapsed() >= Duration::from_secs(5) => {
                            let _ = rustix::process::kill_process_group(
                                pid,
                                rustix::process::Signal::KILL,
                            );
                            break;
                        }
                        _ => {}
                    }
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    });

    let (init_ctx, init_trig) = read_playtime_config_context(&playtime_session_dir)
        .map(|(c, t)| (Some(c), t))
        .unwrap_or((None, 75));
    let mut reducer =
        TurnStreamReducer::new(initial_turn, cfg.preset, motion_mode, init_ctx, init_trig);
    let mut last_flush = Instant::now();
    let mut cancel_deadline: Option<Instant> = None;
    let mut cancel_aborted_wait = false;
    let mut leader_exited_at: Option<Instant> = None;

    // B1.4c + B2: Poll bounded stdout channel concurrently with non-blocking
    // pidfd exit observation! Even when `cancel` is inactive, a descendant
    // retaining an inherited stdout pipe cannot hang the UI past the bounded
    // 200ms post-exit drain window.
    loop {
        if cancel.load(Ordering::Acquire) {
            let bound =
                *cancel_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(7));
            if watch_err
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
                || Instant::now() >= bound
            {
                cancel_aborted_wait = true;
                break;
            }
        }
        if leader_exited_at.is_none() {
            #[cfg(target_os = "linux")]
            let exited = {
                use std::os::fd::AsFd;
                match rustix::process::waitid(
                    rustix::process::WaitId::PidFd(child_pidfd.as_fd()),
                    rustix::process::WaitIdOptions::EXITED
                        | rustix::process::WaitIdOptions::NOHANG
                        | rustix::process::WaitIdOptions::NOWAIT,
                ) {
                    Ok(Some(_)) | Err(rustix::io::Errno::CHILD) => true,
                    Ok(None) | Err(rustix::io::Errno::INTR) | Err(_) => false,
                }
            };
            #[cfg(not(target_os = "linux"))]
            let exited = false;
            if exited {
                leader_exited_at = Some(Instant::now());
            }
        }
        match stdout_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(BoundedLineEvent::Line(line)) => {
                if reducer.context_tokens.is_none()
                    && let Some((c, t)) = read_playtime_config_context(&playtime_session_dir)
                {
                    reducer.context_tokens = Some(c);
                    reducer.usage.context_tokens = Some(c);
                    reducer.trigger_percent = t;
                }
                let hook = reducer.apply_json_line(&line);
                if let Some(StreamHook::AttachMouseImages(refs)) = hook {
                    for img_ref in refs {
                        let loaded = load_mouse_tool_image(
                            notes_path.parent(),
                            &playtime_session_dir,
                            &img_ref,
                            cfg.mouse.url.as_deref(),
                        );
                        if let Some((ext, bytes)) = loaded {
                            let img_id = img_ref.sha256.unwrap_or_else(|| {
                                format!("{}-img-{}", reducer.turn.id, reducer.turn.images.len() + 1)
                            });
                            let img_dir = session_dir.join("images");
                            if ensure_private_dir(&img_dir).is_ok() {
                                let _ = write_atomic_private(
                                    &img_dir.join(format!("{img_id}.{ext}")),
                                    &bytes,
                                );
                            }
                            let mime = if ext == "png" {
                                "image/png"
                            } else {
                                "image/jpeg"
                            };
                            reducer.turn.images.push(TurnImage {
                                id: img_id,
                                label: img_ref.label,
                                mime: mime.into(),
                                bytes,
                            });
                        }
                    }
                }
                let _ = tx.send(WorkerMsg::TurnEvent(ChatEvent::TurnUpdated {
                    session_id: session_id.clone(),
                    turn: reducer.turn.clone(),
                    live_status: reducer.live_status.clone(),
                    context: reducer.context_summary(),
                }));
                ctx.request_repaint();
                if last_flush.elapsed() >= Duration::from_millis(250) {
                    let _ = write_atomic_private(
                        &turn_path,
                        &serde_json::to_vec_pretty(&reducer.turn).unwrap_or_default(),
                    );
                    last_flush = Instant::now();
                }
            }
            Ok(BoundedLineEvent::Oversized) => {
                if reducer.turn.error.is_none() {
                    reducer.turn.error = Some(format!(
                        "Ignored oversized JSON stream line exceeding {MAX_LINE_BYTES} bytes."
                    ));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(exited_at) = leader_exited_at
                    && exited_at.elapsed() >= Duration::from_millis(200)
                {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    stdout_stop.store(true, Ordering::Release);
    drop(stdout_rx);

    // B1.4c: Deadline-aware exit observation without reaping (`NOHANG | NOWAIT`)
    // so the watcher can still service cancellation AND a failed signal or
    // stubborn child never blocks the worker indefinitely.
    if !cancel_aborted_wait {
        loop {
            if cancel.load(Ordering::Acquire) {
                let bound =
                    *cancel_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(7));
                if watch_err
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
                    || Instant::now() >= bound
                {
                    cancel_aborted_wait = true;
                    break;
                }
            }
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsFd;
                match rustix::process::waitid(
                    rustix::process::WaitId::PidFd(child_pidfd.as_fd()),
                    rustix::process::WaitIdOptions::EXITED
                        | rustix::process::WaitIdOptions::NOHANG
                        | rustix::process::WaitIdOptions::NOWAIT,
                ) {
                    Ok(None) => thread::sleep(Duration::from_millis(25)),
                    Err(rustix::io::Errno::INTR) => continue,
                    Ok(Some(_)) | Err(_) => break,
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                match child.try_wait() {
                    Ok(None) => thread::sleep(Duration::from_millis(25)),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(Some(_)) | Err(_) => break,
                }
            }
        }
    }

    done_flag.store(true, Ordering::Release);
    let _ = watcher.join();
    let watcher_signal_err = watch_err.lock().unwrap_or_else(|e| e.into_inner()).take();

    // Reap non-blockingly (with a brief 250ms grace when child already exited);
    // if still live, hand off to the wait-only reaper with `session_fence` held!
    let mut unresolved_exit = false;
    let status: io::Result<Option<std::process::ExitStatus>> = {
        let reap_deadline = if cancel_aborted_wait {
            Instant::now()
        } else {
            Instant::now() + Duration::from_millis(250)
        };
        loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(Some(st)),
                Ok(None) if Instant::now() < reap_deadline => {
                    thread::sleep(Duration::from_millis(15));
                }
                Ok(None) => {
                    unresolved_exit = true;
                    handoff_unresolved_ui_child(child, Some(Arc::clone(&session_fence)));
                    break Ok(None);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    // B3: Non-retryable wait error leaves exit unconfirmed; hold
                    // session fence elevated fail-closed!
                    session_fence.fetch_add(1, Ordering::AcqRel);
                    break Err(err);
                }
            }
        }
    };

    if let Some(sig_err) = watcher_signal_err {
        reducer.turn.needs_recovery = true;
        if reducer.turn.error.is_none() {
            reducer.turn.error = Some(format!("Stop signal warning: {sig_err}"));
        }
    } else if unresolved_exit {
        reducer.turn.needs_recovery = true;
        if reducer.turn.error.is_none() {
            reducer.turn.error =
                Some("Turn stopped while subprocess cleanup is still completing.".into());
        }
    }
    let stderr_bytes = stderr_rx
        .recv_timeout(Duration::from_millis(200))
        .unwrap_or_default();

    if reducer.usage.elapsed_ms.is_none() {
        reducer.usage.elapsed_ms = Some(started_at.elapsed().as_millis() as u64);
    }
    if !reducer.usage.is_empty() {
        reducer.turn.usage = Some(reducer.usage.clone());
    }

    let was_cancelled = cancel.load(Ordering::Acquire);
    let forked_ready = playtime_session_dir.join("config.json").is_file();
    if was_cancelled || unresolved_exit {
        reducer.turn.status = TurnStatus::Stopped;
        reducer.turn.needs_recovery = true;
    } else {
        match status {
            Ok(Some(st)) if st.success() => {
                reducer.turn.status = if reducer.turn.needs_recovery {
                    TurnStatus::Stopped
                } else {
                    TurnStatus::Completed
                };
            }
            Ok(Some(st)) => {
                reducer.turn.status = TurnStatus::Failed;
                let err_tail = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
                reducer.turn.error = Some(if err_tail.is_empty() {
                    format!("playtime-chat exited with status {st}")
                } else {
                    truncate_chars(&err_tail, 600)
                });
                if playtime_session_dir.join("head.json").is_file() {
                    reducer.turn.needs_recovery = true;
                }
            }
            Ok(None) => {
                reducer.turn.status = TurnStatus::Stopped;
                reducer.turn.needs_recovery = true;
            }
            Err(err) => {
                reducer.turn.status = TurnStatus::Failed;
                reducer.turn.needs_recovery = true;
                reducer.turn.error = Some(format!("wait error: {err}"));
            }
        }
    }
    reducer.turn.finished_at = Some(now_rfc3339());
    let _ = write_atomic_private(
        &turn_path,
        &serde_json::to_vec_pretty(&reducer.turn).unwrap_or_default(),
    );

    let context = reducer.context_summary();
    let _ = tx.send(WorkerMsg::TurnDone {
        session_id,
        turn: reducer.turn,
        context,
        forked_ready,
        injected_memory_sig,
    });
    ctx.request_repaint();
}

fn spawn_profile_hold(
    profile: String,
    launcher: PathBuf,
    tx: Sender<WorkerMsg>,
    ctx: Option<egui::Context>,
) {
    thread::spawn(move || {
        let notify = || {
            if let Some(ref c) = ctx {
                c.request_repaint();
            }
        };
        if let Err(err) = ensure_ui_reaper_started() {
            let _ = tx.send(WorkerMsg::HoldFailed(err));
            notify();
            return;
        }
        #[cfg(target_os = "linux")]
        if let Err(err) = preflight_linux_pidfd() {
            let _ = tx.send(WorkerMsg::HoldFailed(format!(
                "Hold process-supervision preflight failed: {err}"
            )));
            notify();
            return;
        }
        let mut cmd = Command::new("python3");
        cmd.arg("-u")
            .arg(&launcher)
            .arg(&profile)
            .arg("--hold")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let _ = tx.send(WorkerMsg::HoldFailed(format!(
                    "Failed to launch {}: {err}",
                    launcher.display()
                )));
                notify();
                return;
            }
        };
        #[cfg(target_os = "linux")]
        let child_pidfd = match open_verified_child_pidfd(&child) {
            Ok(fd) => Some(fd),
            Err(err) => {
                handoff_unresolved_ui_child(child, None);
                let _ = tx.send(WorkerMsg::HoldFailed(format!(
                    "Failed verifying hold child pidfd: {err}"
                )));
                notify();
                return;
            }
        };
        let stdin = child.stdin.take();
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let mut hold = ActiveHold {
                    child: Some(child),
                    #[cfg(target_os = "linux")]
                    pidfd: child_pidfd,
                    stdin,
                };
                hold.release();
                let _ = tx.send(WorkerMsg::HoldFailed("Hold stdout unavailable".into()));
                notify();
                return;
            }
        };
        let stderr_rx = spawn_bounded_pipe_reader(child.stderr.take(), MAX_STDERR_BYTES);
        let hold_stop = Arc::new(AtomicBool::new(false));
        let stdout_rx =
            spawn_bounded_line_reader(Some(stdout), MAX_LINE_BYTES, Arc::clone(&hold_stop));
        let startup_deadline = Instant::now() + Duration::from_secs(180);
        let mut hold_exited_at: Option<Instant> = None;

        loop {
            if Instant::now() >= startup_deadline {
                hold_stop.store(true, Ordering::Release);
                let mut hold = ActiveHold {
                    child: Some(child),
                    #[cfg(target_os = "linux")]
                    pidfd: child_pidfd,
                    stdin,
                };
                hold.release();
                let _ = tx.send(WorkerMsg::HoldFailed(format!(
                    "Hold startup for {profile} timed out after 180s"
                )));
                notify();
                return;
            }
            if hold_exited_at.is_none() {
                #[cfg(target_os = "linux")]
                let exited = child_pidfd.as_ref().is_some_and(|fd| {
                    use std::os::fd::AsFd;
                    matches!(
                        rustix::process::waitid(
                            rustix::process::WaitId::PidFd(fd.as_fd()),
                            rustix::process::WaitIdOptions::EXITED
                                | rustix::process::WaitIdOptions::NOHANG
                                | rustix::process::WaitIdOptions::NOWAIT,
                        ),
                        Ok(Some(_)) | Err(rustix::io::Errno::CHILD)
                    )
                });
                #[cfg(not(target_os = "linux"))]
                let exited = false;
                if exited {
                    hold_exited_at = Some(Instant::now());
                }
            }
            match stdout_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(BoundedLineEvent::Line(line)) => {
                    let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    match ev["event"].as_str() {
                        Some("held") => {
                            let Some(endpoint) = ev["endpoint"].as_str() else {
                                continue;
                            };
                            let Some(lock) = ev["model_lock"].as_str() else {
                                continue;
                            };
                            hold_stop.store(true, Ordering::Release);
                            let model_lock = resolve_held_model_lock(&launcher, lock);
                            let _ = tx.send(WorkerMsg::HoldReady {
                                resolved: ResolvedEndpoint {
                                    endpoint: endpoint.to_owned(),
                                    model_lock,
                                    profile_label: profile.clone(),
                                },
                                hold: ActiveHold {
                                    child: Some(child),
                                    #[cfg(target_os = "linux")]
                                    pidfd: child_pidfd,
                                    stdin,
                                },
                            });
                            notify();
                            return;
                        }
                        Some("failed") | Some("error") => {
                            hold_stop.store(true, Ordering::Release);
                            let reason = ev["message"]
                                .as_str()
                                .or_else(|| ev["reason"].as_str())
                                .unwrap_or("hold failed")
                                .to_owned();
                            let mut hold = ActiveHold {
                                child: Some(child),
                                #[cfg(target_os = "linux")]
                                pidfd: child_pidfd,
                                stdin,
                            };
                            hold.release();
                            let _ = tx.send(WorkerMsg::HoldFailed(reason));
                            notify();
                            return;
                        }
                        Some(other) => {
                            let _ = tx.send(WorkerMsg::HoldStatus(format!("{profile}: {other}…")));
                            notify();
                        }
                        None => {}
                    }
                }
                Ok(BoundedLineEvent::Oversized) => {
                    hold_stop.store(true, Ordering::Release);
                    let mut hold = ActiveHold {
                        child: Some(child),
                        #[cfg(target_os = "linux")]
                        pidfd: child_pidfd,
                        stdin,
                    };
                    hold.release();
                    let _ = tx.send(WorkerMsg::HoldFailed(format!(
                        "Hold for {profile} emitted an oversized stdout line exceeding {MAX_LINE_BYTES} bytes"
                    )));
                    notify();
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(exited_at) = hold_exited_at
                        && exited_at.elapsed() >= Duration::from_millis(200)
                    {
                        hold_stop.store(true, Ordering::Release);
                        let reap_deadline = Instant::now() + Duration::from_secs(2);
                        let mut reaped = false;
                        while Instant::now() < reap_deadline {
                            match child.try_wait() {
                                Ok(Some(_)) => {
                                    reaped = true;
                                    break;
                                }
                                Ok(None) => thread::sleep(Duration::from_millis(20)),
                                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                        if !reaped {
                            handoff_unresolved_ui_child(child, None);
                        }
                        let err_txt = String::from_utf8_lossy(
                            &stderr_rx
                                .recv_timeout(Duration::from_millis(200))
                                .unwrap_or_default(),
                        )
                        .trim()
                        .to_owned();
                        let msg = if err_txt.is_empty() {
                            format!("Hold for {profile} exited before reporting an endpoint")
                        } else {
                            truncate_chars(&err_txt, 500)
                        };
                        let _ = tx.send(WorkerMsg::HoldFailed(msg));
                        notify();
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    hold_stop.store(true, Ordering::Release);
                    let reap_deadline = Instant::now() + Duration::from_secs(2);
                    let mut reaped = false;
                    while Instant::now() < reap_deadline {
                        match child.try_wait() {
                            Ok(Some(_)) => {
                                reaped = true;
                                break;
                            }
                            Ok(None) => thread::sleep(Duration::from_millis(20)),
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => break,
                        }
                    }
                    if !reaped {
                        handoff_unresolved_ui_child(child, None);
                    }
                    let err_txt = String::from_utf8_lossy(
                        &stderr_rx
                            .recv_timeout(Duration::from_millis(200))
                            .unwrap_or_default(),
                    )
                    .trim()
                    .to_owned();
                    let msg = if err_txt.is_empty() {
                        format!("Hold for {profile} exited before reporting an endpoint")
                    } else {
                        truncate_chars(&err_txt, 500)
                    };
                    let _ = tx.send(WorkerMsg::HoldFailed(msg));
                    notify();
                    return;
                }
            }
        }
    });
}

fn resolve_held_model_lock(launcher: &Path, lock_name: &str) -> PathBuf {
    let raw = PathBuf::from(lock_name);
    if raw.is_absolute() && raw.is_file() {
        return raw;
    }
    if let Some(dir) = launcher.parent() {
        let beside = dir.join(lock_name);
        if beside.is_file() {
            return beside;
        }
        // Fallback when running directly from a repo checkout (`scripts/chat/run-strata.py`).
        if let Some(repo_root) = dir.parent().and_then(Path::parent) {
            let in_models = repo_root.join("models").join(lock_name);
            if in_models.is_file() {
                return in_models;
            }
        }
    }
    raw
}

const MAX_CACHED_TOOL_IMAGE_BYTES: usize = 1024 * 1024;

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

fn read_bounded_cached_image(dir: &Path, filename: &str) -> Option<Vec<u8>> {
    use rustix::fs::{Mode, OFlags, openat};
    let dir_fd = openat(
        rustix::fs::CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let dir_file = fs::File::from(dir_fd);
    let file_fd = openat(
        &dir_file,
        filename,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = fs::File::from(file_fd);
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CACHED_TOOL_IMAGE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((MAX_CACHED_TOOL_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_CACHED_TOOL_IMAGE_BYTES {
        return None;
    }
    Some(bytes)
}

fn load_mouse_tool_image(
    notes_dir: Option<&Path>,
    playtime_session_dir: &Path,
    img_ref: &MouseImageRef,
    mouse_url: Option<&str>,
) -> Option<(&'static str, Vec<u8>)> {
    if let Some(sha) = img_ref.sha256.as_deref()
        && !sha.is_empty()
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let alt_ext = if img_ref.ext == "png" { "jpg" } else { "png" };
        let mut search_dirs = Vec::with_capacity(2);
        if let Some(dir) = notes_dir {
            search_dirs.push(dir.join("tool-images"));
        }
        let pt_dir = playtime_session_dir.join("tool-images");
        if !search_dirs.iter().any(|d| d == &pt_dir) {
            search_dirs.push(pt_dir);
        }
        for dir in search_dirs {
            for ext in [img_ref.ext, alt_ext] {
                let filename = format!("{sha}.{ext}");
                if let Some(bytes) = read_bounded_cached_image(&dir, &filename) {
                    if sha.len() == 64 && !sha256_hex(&bytes).eq_ignore_ascii_case(sha) {
                        continue;
                    }
                    return Some((ext, bytes));
                }
            }
        }
    }
    if img_ref.fallback_snapshot
        && let Some(base_url) = mouse_url
        && let Ok((200, bytes)) = http_get_bytes(base_url, "/snapshot.jpg", Duration::from_secs(2))
        && !bytes.is_empty()
    {
        return Some(("jpg", bytes));
    }
    None
}

fn read_playtime_config_context(playtime_dir: &Path) -> Option<(u64, u64)> {
    let raw = fs::read(playtime_dir.join("config.json")).ok()?;
    let val: Value = serde_json::from_slice(&raw).ok()?;
    let context = val["execution"]["limits"]["context_tokens"].as_u64()?;
    let trigger = val["compaction"]["trigger_percent"].as_u64().unwrap_or(75);
    Some((context, trigger))
}

fn read_playtime_context_summary(
    session_dir: &Path,
    playtime_dir: &str,
    recover_from: Option<&str>,
    turns: &[ChatTurn],
) -> Option<ChatContextSummary> {
    let (context_tokens, trigger_percent) =
        read_playtime_config_context(&session_dir.join(playtime_dir))
            .or_else(|| {
                recover_from.and_then(|d| read_playtime_config_context(&session_dir.join(d)))
            })
            .map(|(c, t)| (Some(c), t))
            .unwrap_or((None, 75));
    let used = turns
        .iter()
        .rev()
        .find_map(|t| t.usage.as_ref().and_then(|u| u.context_input_tokens));
    let compactions = turns
        .iter()
        .filter(|t| t.usage.as_ref().is_some_and(|u| u.compacted))
        .count() as u64;
    if context_tokens.is_none() && used.is_none() && compactions == 0 {
        return None;
    }
    let percent = match (used, context_tokens) {
        (Some(u), Some(t)) if t > 0 => Some((u.saturating_mul(100) / t).min(100)),
        _ => None,
    };
    Some(ChatContextSummary {
        context_tokens,
        used_tokens: used,
        percent,
        trigger_percent,
        trigger_tokens: None,
        compactions,
    })
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)
}

fn is_safe_image_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    limit: usize,
) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    if let Some(mut stream) = pipe {
        let _ = thread::Builder::new()
            .name("playtime-ui-pipe".into())
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = stream.by_ref().take(limit as u64).read_to_end(&mut buf);
                // Keep draining past the capture cap to avoid spurious SIGPIPE on verbose children.
                let _ = io::copy(&mut stream, &mut io::sink());
                let _ = tx.send(buf);
            });
    } else {
        let _ = tx.send(Vec::new());
    }
    rx
}

enum BoundedLineEvent {
    Line(String),
    Oversized,
}

fn spawn_bounded_line_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    max_line_bytes: usize,
    stop: Arc<AtomicBool>,
) -> Receiver<BoundedLineEvent> {
    // B2: Use a bounded `sync_channel` so queued stdout memory cannot grow without limit.
    let (tx, rx) = mpsc::sync_channel::<BoundedLineEvent>(256);
    if let Some(stream) = pipe {
        let _ = thread::Builder::new()
            .name("playtime-ui-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut raw = Vec::new();
                let send_event = |ev: BoundedLineEvent| -> bool {
                    let mut pending = ev;
                    loop {
                        if stop.load(Ordering::Acquire) {
                            return false;
                        }
                        match tx.try_send(pending) {
                            Ok(()) => return true,
                            Err(TrySendError::Full(returned)) => {
                                pending = returned;
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(TrySendError::Disconnected(_)) => return false,
                        }
                    }
                };
                loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    raw.clear();
                    match reader
                        .by_ref()
                        .take((max_line_bytes + 1) as u64)
                        .read_until(b'\n', &mut raw)
                    {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if raw.len() > max_line_bytes && !raw.ends_with(b"\n") {
                                // Explicitly drain and reject oversized lines instead of
                                // splitting them into malformed JSON fragments (B2).
                                let mut discard = [0u8; 4096];
                                loop {
                                    if stop.load(Ordering::Acquire) {
                                        return;
                                    }
                                    match reader.read(&mut discard) {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            if discard[..n].contains(&b'\n') {
                                                break;
                                            }
                                        }
                                    }
                                }
                                if !send_event(BoundedLineEvent::Oversized) {
                                    break;
                                }
                            } else {
                                let line = String::from_utf8_lossy(&raw).into_owned();
                                if !send_event(BoundedLineEvent::Line(line)) {
                                    break;
                                }
                            }
                        }
                    }
                }
            });
    }
    rx
}

type UiReaperEntry = (Child, Option<Arc<AtomicUsize>>);

/// Evaluates one `try_wait()` poll for a fenced child in the wait-only reaper (B3).
/// Returns `true` to retain the child for future polling, `false` to remove it.
///
/// INVARIANT: `fence` is decremented ONLY on confirmed exit (`Ok(Some(_))`).
/// Non-retryable wait errors (such as `EPERM` / `ECHILD`) remove the unpollable
/// handle while leaving `fence` permanently elevated fail-closed!
fn reap_step_with_fence(
    wait_res: io::Result<Option<std::process::ExitStatus>>,
    fence: Option<&AtomicUsize>,
) -> bool {
    match wait_res {
        Ok(Some(_)) => {
            if let Some(f) = fence {
                f.fetch_sub(1, Ordering::AcqRel);
            }
            false
        }
        Ok(None) => true,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => true,
        Err(_) => {
            // Ownership/exit unconfirmed: keep session fence elevated fail-closed!
            false
        }
    }
}

fn ensure_ui_reaper_started() -> Result<Sender<UiReaperEntry>, String> {
    static UI_REAPER_TX: Mutex<Option<Sender<UiReaperEntry>>> = Mutex::new(None);
    let mut guard = UI_REAPER_TX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref tx) = *guard {
        return Ok(tx.clone());
    }
    let (tx, rx) = mpsc::channel::<UiReaperEntry>();
    thread::Builder::new()
        .name("playtime-ui-reaper".into())
        .spawn(move || {
            let mut children: Vec<UiReaperEntry> = Vec::new();
            loop {
                if children.is_empty() {
                    match rx.recv() {
                        Ok(item) => children.push(item),
                        Err(_) => break,
                    }
                } else {
                    match rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(item) => children.push(item),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {}
                    }
                }
                while let Ok(item) = rx.try_recv() {
                    children.push(item);
                }
                children
                    .retain_mut(|(c, fence)| reap_step_with_fence(c.try_wait(), fence.as_deref()));
            }
        })
        .map_err(|e| format!("failed spawning pre-established UI reaper thread: {e}"))?;
    *guard = Some(tx.clone());
    Ok(tx)
}

fn handoff_unresolved_ui_child_inner(
    mut child: Child,
    session_fence: Option<Arc<AtomicUsize>>,
    already_elevated: bool,
) {
    let _ = child.stdin.take();
    let _ = child.stdout.take();
    let _ = child.stderr.take();

    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                if already_elevated && let Some(ref fence) = session_fence {
                    fence.fetch_sub(1, Ordering::AcqRel);
                }
                return;
            }
            Ok(None) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                // Non-retryable wait error: keep fence elevated fail-closed!
                if !already_elevated && let Some(ref fence) = session_fence {
                    fence.fetch_add(1, Ordering::AcqRel);
                }
                return;
            }
        }
    }

    if !already_elevated && let Some(ref fence) = session_fence {
        fence.fetch_add(1, Ordering::AcqRel);
    }
    if let Ok(tx) = ensure_ui_reaper_started()
        && let Err(mpsc::SendError((still_child, fence))) = tx.send((child, session_fence))
    {
        // Retain ownership in a dedicated fallback wait thread if the channel
        // ever closed; only clear fence on confirmed exit.
        let _ = thread::Builder::new()
            .name("playtime-ui-reaper-fallback".into())
            .spawn(move || {
                let mut c = still_child;
                if c.wait().is_ok()
                    && let Some(f) = fence
                {
                    f.fetch_sub(1, Ordering::AcqRel);
                }
            });
    }
}

/// Hands an unreaped UI child to the pre-established wait-only reaper service
/// (B1.4c/B3), closing all inherited pipes and elevating `session_fence` until
/// `try_wait()` confirms child exit.
fn handoff_unresolved_ui_child(child: Child, session_fence: Option<Arc<AtomicUsize>>) {
    handoff_unresolved_ui_child_inner(child, session_fence, false);
}

/// Transfers an unreaped UI child whose `session_fence` was already incremented
/// prior to spawn directly to the wait-only reaper service without double-counting.
#[cfg(target_os = "linux")]
fn handoff_already_fenced_ui_child(child: Child, session_fence: Arc<AtomicUsize>) {
    handoff_unresolved_ui_child_inner(child, Some(session_fence), true);
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PidfdSignalOutcome {
    Signaled,
    NotLive,
}

#[cfg(target_os = "linux")]
fn parse_ui_sigchld_ignored(status_text: &str) -> Result<bool, String> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("SigIgn:") {
            let mask = u64::from_str_radix(rest.trim(), 16)
                .map_err(|e| format!("invalid SigIgn hex in /proc/self/status: {e}"))?;
            return Ok((mask & (1u64 << 16)) != 0);
        }
    }
    Err("missing SigIgn line in /proc/self/status".into())
}

#[cfg(target_os = "linux")]
fn preflight_linux_pidfd() -> Result<(), String> {
    use std::os::fd::AsFd;
    let status = fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("failed reading /proc/self/status: {e}"))?;
    if parse_ui_sigchld_ignored(&status)? {
        return Err("SIGCHLD is ignored (SIG_IGN); cannot guarantee safe child reaping".into());
    }
    let me = rustix::process::getpid();
    let self_fd = rustix::process::pidfd_open(me, rustix::process::PidfdFlags::empty())
        .map_err(|e| format!("pidfd_open unsupported: {e}"))?;
    match rustix::process::waitid(
        rustix::process::WaitId::PidFd(self_fd.as_fd()),
        rustix::process::WaitIdOptions::EXITED
            | rustix::process::WaitIdOptions::NOHANG
            | rustix::process::WaitIdOptions::NOWAIT,
    ) {
        Err(rustix::io::Errno::CHILD) => Ok(()),
        Err(e) => Err(format!("waitid(P_PIDFD) unsupported: {e}")),
        Ok(_) => Err("unexpected waitid(P_PIDFD) success on self".into()),
    }
}

#[cfg(target_os = "linux")]
fn open_verified_child_pidfd(child: &std::process::Child) -> Result<rustix::fd::OwnedFd, String> {
    use std::os::fd::AsFd;
    let raw = i32::try_from(child.id()).map_err(|_| "child PID out of i32 range".to_owned())?;
    let pid = rustix::process::Pid::from_raw(raw).ok_or("invalid child PID 0")?;
    let fd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
        .map_err(|e| format!("pidfd_open({raw}) failed: {e}"))?;
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::PidFd(fd.as_fd()),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOHANG
                | rustix::process::WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => return Ok(fd),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(format!("waitid(P_PIDFD) rejected child {raw}: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
fn signal_verified_with_ops<W, S>(
    mut check_waitid: W,
    mut send_sig: S,
) -> Result<PidfdSignalOutcome, String>
where
    W: FnMut() -> Result<Option<()>, rustix::io::Errno>,
    S: FnMut() -> Result<(), rustix::io::Errno>,
{
    loop {
        match check_waitid() {
            Ok(None) => match send_sig() {
                Ok(()) => return Ok(PidfdSignalOutcome::Signaled),
                Err(rustix::io::Errno::SRCH) => return Ok(PidfdSignalOutcome::NotLive),
                Err(e) => return Err(format!("pidfd_send_signal failed: {e}")),
            },
            Ok(Some(())) | Err(rustix::io::Errno::CHILD) => {
                return Ok(PidfdSignalOutcome::NotLive);
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(format!("waitid(P_PIDFD) failed: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
fn signal_verified_child_pidfd(
    fd: &rustix::fd::OwnedFd,
    sig: rustix::process::Signal,
) -> Result<PidfdSignalOutcome, String> {
    use std::os::fd::AsFd;
    signal_verified_with_ops(
        || {
            rustix::process::waitid(
                rustix::process::WaitId::PidFd(fd.as_fd()),
                rustix::process::WaitIdOptions::EXITED
                    | rustix::process::WaitIdOptions::NOHANG
                    | rustix::process::WaitIdOptions::NOWAIT,
            )
            .map(|opt| opt.map(|_| ()))
        },
        || rustix::process::pidfd_send_signal(fd, sig),
    )
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, renameat, statat, unlinkat};
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != ".." && !n.contains('/'))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid destination filename")
        })?;
    ensure_private_dir(parent)?;
    let dir_fd = openat(
        rustix::fs::CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let dir_file = fs::File::from(dir_fd);
    if let Ok(st) = statat(&dir_file, filename, AtFlags::SYMLINK_NOFOLLOW)
        && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to overwrite symlink {}", path.display()),
        ));
    }
    let tmp_name = format!(".{filename}.{}.tmp", new_unique_id("w"));
    let tmp_fd = openat(
        &dir_file,
        &tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let mut file = fs::File::from(tmp_fd);
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = unlinkat(&dir_file, &tmp_name, AtFlags::empty());
        return Err(err);
    }
    drop(file);
    if let Err(err) = renameat(&dir_file, &tmp_name, &dir_file, filename).map_err(io::Error::from) {
        let _ = unlinkat(&dir_file, &tmp_name, AtFlags::empty());
        return Err(err);
    }
    Ok(())
}

fn append_bounded(dst: &mut String, src: &str, max_bytes: usize) {
    let avail = max_bytes.saturating_sub(dst.len());
    if avail == 0 {
        return;
    }
    let mut end = src.len().min(avail);
    while end > 0 && !src.is_char_boundary(end) {
        end -= 1;
    }
    dst.push_str(&src[..end]);
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn derive_session_title(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Chat");
    truncate_chars(first_line.trim(), 64)
}

/// Default private directory for persisted UI chat sessions
/// (`~/.local/state/playtime-chat-ui`).
pub fn default_state_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".local/state/playtime-chat-ui")
    } else {
        PathBuf::from(".playtime-chat-ui")
    }
}

/// Locate the `playtime-chat` binary from an explicit path, `PLAYTIME_CHAT_BIN`,
/// a sibling next to the current executable or launcher, `~/.local/lib/playtime-chat`,
/// or `PATH`.
pub fn resolve_playtime_chat_bin(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if let Ok(env_bin) = std::env::var("PLAYTIME_CHAT_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("playtime-chat");
        if sibling.is_file() {
            return sibling;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let installed = PathBuf::from(home).join(".local/lib/playtime-chat/playtime-chat");
        if installed.is_file() {
            return installed;
        }
    }
    PathBuf::from("playtime-chat")
}

/// Locate Playtime's `run-strata.py` hold launcher from an explicit path,
/// `PLAYTIME_CHAT_LAUNCHER`, `~/.local/lib/playtime-chat/run-strata.py`, or a
/// checkout's `scripts/chat/run-strata.py`.
pub fn resolve_launcher(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("launcher not found: {}", path.display()))
        };
    }
    let mut candidates = Vec::new();
    if let Ok(env_launcher) = std::env::var("PLAYTIME_CHAT_LAUNCHER") {
        candidates.push(PathBuf::from(env_launcher));
    }
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".local/lib/playtime-chat/run-strata.py"));
    }
    candidates.push(PathBuf::from("scripts/chat/run-strata.py"));
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1).take(4) {
            candidates.push(anc.join("scripts/chat/run-strata.py"));
        }
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            "could not find run-strata.py; pass --launcher /path/to/run-strata.py or install via scripts/install-chat-launcher.sh".to_owned()
        })
}

/// Derive a compact display label from a reviewed `*.lock.json` path.
pub fn derive_lock_label(lock_path: &Path) -> String {
    lock_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|name| name.strip_suffix(".lock.json").unwrap_or(name).to_owned())
        .unwrap_or_else(|| "playtime-model".into())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_rfc3339(secs)
}

fn format_unix_rfc3339(unix_secs: u64) -> String {
    // Civil date from Unix days (Howard Hinnant's algorithm, UTC).
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn new_unique_id(prefix: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos:x}-{seq:x}")
}

/// Minimal stdlib HTTP/1.1 client for local `moused` endpoints (`/snapshot.jpg`,
/// `/step`, `/roam`, `/stop`) — avoids pulling an async runtime into `playtime-chat-ui`.
fn parse_http_host_port(base_url: &str) -> Result<(String, String), String> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported URL scheme (expected http://): {base_url}"))?;
    let host_port = rest.split('/').next().unwrap_or("").trim();
    if host_port.is_empty() {
        return Err(format!("missing host in URL: {base_url}"));
    }
    let addr = if host_port.contains(':') {
        host_port.to_owned()
    } else {
        format!("{host_port}:80")
    };
    Ok((host_port.to_owned(), addr))
}

fn http_request_raw(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let (host_hdr, addr_str) = parse_http_host_port(base_url)?;
    let mut addrs = addr_str
        .to_socket_addrs()
        .map_err(|e| format!("resolve {addr_str}: {e}"))?;
    let mut sock = None;
    for a in &mut addrs {
        if a.is_ipv4() {
            sock = Some(a);
            break;
        }
        if sock.is_none() {
            sock = Some(a);
        }
    }
    let sock = sock.ok_or_else(|| format!("no address for {addr_str}"))?;
    let mut stream = TcpStream::connect_timeout(&sock, Duration::from_secs(2))
        .map_err(|e| format!("connect {addr_str}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let payload = body.unwrap_or(&[]);
    let header = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n")
    };
    let mut req = Vec::with_capacity(header.len() + payload.len());
    req.extend_from_slice(header.as_bytes());
    req.extend_from_slice(payload);
    stream
        .write_all(&req)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write {path}: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read {path}: {e}"))?;
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_owned())?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| "missing HTTP status code".to_owned())?;
    Ok((status, raw[sep + 4..].to_vec()))
}

fn http_get_bytes(base_url: &str, path: &str, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    http_request_raw(base_url, "GET", path, None, timeout)
}

fn http_post_json(
    base_url: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let encoded = body.map(|v| serde_json::to_vec(v).unwrap_or_default());
    let (status, raw) = http_request_raw(base_url, "POST", path, encoded.as_deref(), timeout)?;
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}

fn http_delete_json(
    base_url: &str,
    path: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let (status, raw) = http_request_raw(base_url, "DELETE", path, None, timeout)?;
    Ok((status, String::from_utf8_lossy(&raw).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn reducer_parses_stream_chunks_tools_compaction_and_mouse_motion_proposal() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t1".into(),
                prompt: "Look and cruise".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::ReadOnly,
            Some(262_144),
            75,
        );

        let lines = [
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"model","data":{"purpose":"work","context_input_bound":20600}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"chunk","chunk":{"thinking":"Check camera first."}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":2,"kind":{"kind":"tool","data":{"name":"look","arguments":{}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"camera_mount":"fixed","width":640,"height":480,"sha256":"abc123"}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":3,"kind":{"kind":"tool","data":{"name":"get_map_image","arguments":{}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"image_sha256":"deadbeef","space":{"revision":4877}}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":4,"kind":{"kind":"tool","data":{"name":"drive_around","arguments":{"mode":"cruise","duration_s":15.0,"speed_mps":0.14}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":false,"reason":"motion_disabled","vetoed":true}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":5,"kind":{"kind":"model","data":{"purpose":"compaction","context_input_bound":198000}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"chunk","chunk":{"content":"Internal compaction summary that stays hidden."}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":6,"kind":{"kind":"model","data":{"purpose":"work","context_input_bound":42000}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"chunk","chunk":{"content":"Proposed a 15s cruise card."}}}"#,
            r#"{"schema_version":1,"event":{"type":"stopped","result":{"reason":"agent_finished","usage":{"known_generated_tokens":345}}}}"#,
        ];

        let mut hooks = Vec::new();
        for line in lines {
            if let Some(h) = reducer.apply_json_line(line) {
                hooks.push(h);
            }
        }

        assert_eq!(
            hooks,
            vec![
                StreamHook::AttachMouseImages(vec![MouseImageRef {
                    sha256: Some("abc123".into()),
                    ext: "jpg",
                    label: "Mouse look (fixed)".into(),
                    fallback_snapshot: true,
                }]),
                StreamHook::AttachMouseImages(vec![MouseImageRef {
                    sha256: Some("deadbeef".into()),
                    ext: "png",
                    label: "Mouse map rev 4877".into(),
                    fallback_snapshot: false,
                }]),
            ]
        );
        assert_eq!(reducer.turn.thinking_text, "Check camera first.");
        assert_eq!(reducer.turn.assistant_text, "Proposed a 15s cruise card.");
        assert_eq!(reducer.turn.tools.len(), 3);
        assert_eq!(reducer.turn.tools[0].status, ToolStatus::Done);
        assert_eq!(reducer.turn.tools[1].status, ToolStatus::Done);
        assert_eq!(reducer.turn.tools[2].status, ToolStatus::Error);
        assert_eq!(reducer.turn.proposals.len(), 1);
        assert_eq!(reducer.turn.proposals[0].action, "drive_around");
        assert_eq!(reducer.turn.proposals[0].status, ProposalStatus::Pending);
        assert_eq!(reducer.turn.proposals[0].payload["endpoint"], "/roam");
        assert!(!reducer.turn.needs_recovery);
        let ctx = reducer.context_summary().expect("context summary");
        assert_eq!(ctx.used_tokens, Some(42_000));
        assert_eq!(ctx.compactions, 1);
        assert_eq!(
            reducer.turn.usage.as_ref().and_then(|u| u.generated_tokens),
            Some(345)
        );
    }

    #[test]
    fn confirm_mouse_proposal_posts_roam_to_loopback_moused() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req = Vec::new();
            let mut chunk = [0u8; 2048];
            while let Ok(n) = s.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&chunk[..n]);
                if let Some(sep) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&req[..sep]);
                    let clen = head
                        .lines()
                        .find_map(|l| {
                            l.split_once(':').and_then(|(k, v)| {
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                        })
                        .unwrap_or(0);
                    if req.len() >= sep + 4 + clen {
                        break;
                    }
                }
            }
            let txt = String::from_utf8_lossy(&req).into_owned();
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"ok\":true,\"started\":true}";
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
            txt
        });

        let card = build_mouse_motion_proposal(
            "t9",
            1,
            "drive_around",
            &json!({"mode": "cruise", "duration_s": 12.0, "speed_mps": 0.14}),
        )
        .unwrap();
        let summary = execute_mouse_proposal(&format!("http://{addr}"), &card).unwrap();
        let raw_req = srv.join().unwrap();
        assert!(raw_req.starts_with("POST /roam HTTP/1.1"), "{raw_req}");
        assert!(raw_req.contains("\"duration_s\":12.0"), "{raw_req}");
        assert!(summary.contains("Accepted"), "{summary}");
    }

    #[test]
    fn runner_executes_fake_playtime_chat_subprocess_and_persists_session() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-chat-ui-test"));
        ensure_private_dir(&tmp).unwrap();
        let fake_bin = tmp.join("fake-playtime-chat.sh");
        let script = r#"#!/usr/bin/env bash
printf '{"schema_version":1,"event":{"type":"started","turn":"turn-1"}}\n'
printf '{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"model","data":{"purpose":"work","context_input_bound":1200}}}}}\n'
printf '{"schema_version":1,"event":{"type":"chunk","chunk":{"content":"Hello from fake playtime-chat!"}}}\n'
printf '{"schema_version":1,"event":{"type":"stopped","result":{"reason":"agent_finished","usage":{"known_generated_tokens":19}}}}\n'
"#;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o700)
            .open(&fake_bin)
            .unwrap();
        f.write_all(script.as_bytes()).unwrap();
        drop(f);

        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Direct {
                endpoint: "http://127.0.0.1:1/v1".into(),
                model_lock: tmp.join("lock.json"),
                profile_label: "test-model".into(),
            },
            playtime_chat_bin: fake_bin,
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                sim: true,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };

        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        runner.dispatch(
            &ctx,
            ChatCommand::SendPrompt {
                session_id: None,
                prompt: "Say hello".into(),
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finished: Option<ChatTurn> = None;
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::TurnFinished { turn, .. } = ev {
                    finished = Some(turn);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        let turn = finished.expect("turn should finish");
        assert_eq!(turn.status, TurnStatus::Completed);
        assert_eq!(turn.assistant_text, "Hello from fake playtime-chat!");
        assert_eq!(
            turn.usage.as_ref().and_then(|u| u.generated_tokens),
            Some(19)
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn profile_hold_uses_profile_before_hold_resolves_lock_and_releases_cleanly() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-hold-test"));
        ensure_private_dir(&tmp).unwrap();
        let lock_file = tmp.join("demo-v1.lock.json");
        fs::write(&lock_file, b"{}").unwrap();
        let release_marker = tmp.join("released.txt");
        let fake_launcher = tmp.join("run-strata.py");
        let py = format!(
            r#"import json, sys
assert sys.argv[1:] == ["demo-profile", "--hold"], f"bad argv: {{sys.argv[1:]}}"
print(json.dumps({{"schema_version":1,"protocol":"hold_v1","event":"held","profile":"demo-profile","endpoint":"http://127.0.0.1:18092/v1","model_lock":"demo-v1.lock.json"}}), flush=True)
cmd = sys.stdin.readline()
with open({marker:?}, "w") as f:
    f.write(cmd)
"#,
            marker = release_marker.to_string_lossy()
        );
        fs::write(&fake_launcher, py).unwrap();

        let (tx, rx) = mpsc::channel();
        spawn_profile_hold("demo-profile".into(), fake_launcher, tx, None);
        let msg = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("should receive HoldReady");
        match msg {
            WorkerMsg::HoldReady { resolved, mut hold } => {
                assert_eq!(resolved.endpoint, "http://127.0.0.1:18092/v1");
                assert_eq!(resolved.model_lock, lock_file);
                hold.release();
            }
            WorkerMsg::HoldFailed(err) => panic!("unexpected hold failure: {err}"),
            _ => panic!("unexpected worker message"),
        }
        assert_eq!(fs::read_to_string(&release_marker).unwrap(), "release\n");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unix_rfc3339_formats_epoch_and_leap_dates() {
        assert_eq!(format_unix_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_rfc3339(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_unix_rfc3339(1_766_707_205), "2025-12-26T00:00:05Z");
    }

    #[test]
    fn toggling_motion_mode_updates_current_session_in_place() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-midchat-toggle"));
        ensure_private_dir(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                sim: true,
                initial_motion_mode: MotionMode::ReadOnly,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };

        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let original_sid = runner
            .selected_session
            .clone()
            .expect("demo seeds an initial session");
        assert_eq!(runner.sessions.len(), 1);
        assert_eq!(runner.motion_mode, MotionMode::ReadOnly);

        runner.dispatch(&ctx, ChatCommand::SetMotionMode(MotionMode::Armed));
        let events = runner.poll(&ctx);
        assert_eq!(runner.sessions.len(), 1, "must not open a new session");
        assert_eq!(
            runner.selected_session.as_deref(),
            Some(original_sid.as_str())
        );
        assert_eq!(runner.motion_mode, MotionMode::Armed);
        assert_eq!(runner.sessions[0].motion_mode, Some(MotionMode::Armed));
        assert!(events.iter().any(|ev| matches!(
            ev,
            ChatEvent::ConfigUpdated(cfg) if cfg.motion_mode == Some(MotionMode::Armed)
        )));

        runner.dispatch(&ctx, ChatCommand::SetMotionMode(MotionMode::ReadOnly));
        let _ = runner.poll(&ctx);
        assert_eq!(runner.sessions.len(), 1);
        assert_eq!(runner.motion_mode, MotionMode::ReadOnly);
        assert_eq!(runner.sessions[0].motion_mode, Some(MotionMode::ReadOnly));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn recover_session_runs_separate_fork_before_prompt_turn() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(new_unique_id("playtime-recover-ui-test"));
        ensure_private_dir(&tmp).unwrap();
        let fake_bin = tmp.join("fake-playtime-chat.sh");
        let calls_log = tmp.join("calls.log");
        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> {calls:?}
has_recover=0
has_session=0
has_prompt=0
state_dir=""
session_dir=""
notes_file=""
args=("$@")
for ((i=0; i<${{#args[@]}}; i++)); do
  case "${{args[$i]}}" in
    --recover-interrupted) has_recover=1 ;;
    --session) has_session=1; session_dir="${{args[$((i+1))]}}" ;;
    --prompt) has_prompt=1 ;;
    --state-dir) state_dir="${{args[$((i+1))]}}" ;;
    --notes-file) notes_file="${{args[$((i+1))]}}" ;;
  esac
done
if [[ $has_recover -eq 1 ]]; then
  if [[ $has_session -eq 1 || $has_prompt -eq 1 ]]; then
    echo "error: --recover-interrupted cannot be combined with --session or --prompt" >&2
    exit 2
  fi
  out="$state_dir/session-recovered"
  mkdir -p "$out"
  echo '{{"execution":{{"limits":{{"context_tokens":131072}}}},"compaction":{{"trigger_percent":75}}}}' > "$out/config.json"
  echo "{{\"notes_path\":\"$notes_file\"}}" > "$out/mouse-execution.json"
  echo "Session: $out" >&2
  exit 0
fi
if [[ ! -f "$session_dir/config.json" ]]; then
  echo "missing recovered config.json in $session_dir" >&2
  exit 1
fi
printf '{{"schema_version":1,"event":{{"type":"started","turn":"turn-2"}}}}\n'
printf '{{"schema_version":1,"event":{{"type":"chunk","chunk":{{"content":"Recovered cleanly!"}}}}}}\n'
printf '{{"schema_version":1,"event":{{"type":"stopped","result":{{"reason":"agent_finished","usage":{{"known_generated_tokens":8}}}}}}}}\n'
"#,
            calls = calls_log.to_string_lossy()
        );
        fs::write(&fake_bin, script).unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let lock_file = tmp.join("demo-v1.lock.json");
        fs::write(&lock_file, b"{}").unwrap();

        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Direct {
                endpoint: "http://127.0.0.1:9/v1".into(),
                model_lock: lock_file,
                profile_label: "demo".into(),
            },
            playtime_chat_bin: fake_bin,
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                sim: true,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };

        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);

        // Seed an interrupted session with a bound legacy notes_path.
        let meta = runner.create_session(Some(MotionMode::ReadOnly)).unwrap();
        let sid = meta.id.clone();
        let old_pt = runner.session_dir(&sid).join("playtime");
        ensure_private_dir(&old_pt).unwrap();
        let bound_notes = old_pt.join("mouse-notes.md");
        fs::write(old_pt.join("head.json"), b"{}").unwrap();
        fs::write(
            old_pt.join("mouse-execution.json"),
            serde_json::to_vec(&json!({"notes_path": bound_notes})).unwrap(),
        )
        .unwrap();

        runner.dispatch(
            &ctx,
            ChatCommand::RecoverSession {
                session_id: sid.clone(),
            },
        );
        let _ = runner.poll(&ctx);
        runner.dispatch(
            &ctx,
            ChatCommand::SendPrompt {
                session_id: Some(sid.clone()),
                prompt: "Continue survey".into(),
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finished: Option<ChatTurn> = None;
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::TurnFinished { turn, .. } = ev {
                    finished = Some(turn);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        let turn = finished.expect("recovered turn should complete");
        assert_eq!(turn.status, TurnStatus::Completed, "err={:?}", turn.error);
        assert_eq!(turn.assistant_text, "Recovered cleanly!");
        let calls = fs::read_to_string(&calls_log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "expected recover step + prompt step: {calls}"
        );
        assert!(lines[0].contains("--recover-interrupted"));
        assert!(!lines[0].contains("--session"));
        assert!(!lines[0].contains("--prompt"));
        assert!(lines[0].contains(&bound_notes.to_string_lossy().to_string()));
        assert!(lines[1].contains("--session"));
        assert!(lines[1].contains("--prompt"));
        assert!(!lines[1].contains("--recover-interrupted"));
        assert!(lines[1].contains(&bound_notes.to_string_lossy().to_string()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn save_and_clear_notes_commands_manage_per_session_memory_file() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-notes-ui-test"));
        ensure_private_dir(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                sim: true,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let sid = runner.selected_session.clone().unwrap();
        let notes_path = runner.session_notes_path(&sid).unwrap();
        assert!(!notes_path.exists());

        runner.dispatch(
            &ctx,
            ChatCommand::SaveNotes {
                session_id: sid.clone(),
                content: "- Green Totoro at 0°".into(),
            },
        );
        let events = runner.poll(&ctx);
        assert_eq!(
            fs::read_to_string(&notes_path).unwrap(),
            "- Green Totoro at 0°"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            ChatEvent::NotesUpdated { content, .. } if content == "- Green Totoro at 0°"
        )));

        runner.dispatch(&ctx, ChatCommand::ClearNotes { session_id: sid });
        let events = runner.poll(&ctx);
        assert!(!notes_path.exists());
        assert!(events.iter().any(|e| matches!(
            e,
            ChatEvent::NotesUpdated { content, .. } if content.is_empty()
        )));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn survey_attaches_pano_and_depth_ring_and_loads_from_session_tool_images() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-survey".into(),
                prompt: "Run a 360 survey".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::Armed,
            Some(131_072),
            75,
        );
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"survey_from_here","arguments":{}}}}}}"#
            )
            .is_none());
        let hook = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"stops_requested":6,"stops_completed":6,"panorama_sha256":"aabbcc11","depth_ring_sha256":"ddeeff22","low_hazards":[]}}}"#,
        );
        assert_eq!(
            hook,
            Some(StreamHook::AttachMouseImages(vec![
                MouseImageRef {
                    sha256: Some("aabbcc11".into()),
                    ext: "jpg",
                    label: "360° Survey Panorama (6/6 stops)".into(),
                    fallback_snapshot: false,
                },
                MouseImageRef {
                    sha256: Some("ddeeff22".into()),
                    ext: "png",
                    label: "360° Depth + LiDAR Ring (6/6 stops)".into(),
                    fallback_snapshot: false,
                },
            ]))
        );

        let tmp = std::env::temp_dir().join(new_unique_id("playtime-tool-img-load"));
        let session_dir = tmp.join("sess-1");
        let playtime_dir = session_dir.join("playtime");
        ensure_private_dir(&session_dir.join("tool-images")).unwrap();
        ensure_private_dir(&playtime_dir.join("tool-images")).unwrap();
        fs::write(session_dir.join("tool-images/aabbcc11.jpg"), b"pano-bytes").unwrap();
        fs::write(
            playtime_dir.join("tool-images/ddeeff22.png"),
            b"legacy-ring-bytes",
        )
        .unwrap();

        let (ext1, bytes1) = load_mouse_tool_image(
            Some(&session_dir),
            &playtime_dir,
            &MouseImageRef {
                sha256: Some("aabbcc11".into()),
                ext: "jpg",
                label: "pano".into(),
                fallback_snapshot: false,
            },
            None,
        )
        .expect("should load image from session_dir/tool-images");
        assert_eq!(ext1, "jpg");
        assert_eq!(bytes1, b"pano-bytes");

        let (ext2, bytes2) = load_mouse_tool_image(
            Some(&session_dir),
            &playtime_dir,
            &MouseImageRef {
                sha256: Some("ddeeff22".into()),
                ext: "png",
                label: "ring".into(),
                fallback_snapshot: false,
            },
            None,
        )
        .expect("should fall back to playtime_dir/tool-images");
        assert_eq!(ext2, "png");
        assert_eq!(bytes2, b"legacy-ring-bytes");

        // N2: full 64-hex digests verify bytes against SHA-256 and reject tampering/symlinks.
        let good_bytes = b"verified-stage-png-bytes";
        let good_sha = sha256_hex(good_bytes);
        fs::write(
            session_dir.join(format!("tool-images/{good_sha}.png")),
            good_bytes,
        )
        .unwrap();
        let (ext3, bytes3) = load_mouse_tool_image(
            Some(&session_dir),
            &playtime_dir,
            &MouseImageRef {
                sha256: Some(good_sha.clone()),
                ext: "png",
                label: "stage".into(),
                fallback_snapshot: false,
            },
            None,
        )
        .expect("verified digest must load");
        assert_eq!(ext3, "png");
        assert_eq!(bytes3, good_bytes);

        let wrong_sha = "0".repeat(64);
        fs::write(
            session_dir.join(format!("tool-images/{wrong_sha}.png")),
            b"tampered-bytes",
        )
        .unwrap();
        assert!(
            load_mouse_tool_image(
                Some(&session_dir),
                &playtime_dir,
                &MouseImageRef {
                    sha256: Some(wrong_sha),
                    ext: "png",
                    label: "tampered".into(),
                    fallback_snapshot: false,
                },
                None,
            )
            .is_none(),
            "digest mismatch must be rejected"
        );

        // Use the EXACT matching digest so the symlink check itself (not digest
        // mismatch) is what rejects the symlinked cache entry.
        let sym_sha = good_sha.clone();
        let sym_dir = tmp.join("sym-case");
        fs::create_dir_all(sym_dir.join("tool-images")).unwrap();
        let outside = tmp.join("outside.png");
        fs::write(&outside, good_bytes).unwrap();
        std::os::unix::fs::symlink(&outside, sym_dir.join(format!("tool-images/{sym_sha}.png")))
            .unwrap();
        assert!(
            load_mouse_tool_image(
                Some(&sym_dir),
                &playtime_dir,
                &MouseImageRef {
                    sha256: Some(sym_sha.clone()),
                    ext: "png",
                    label: "symlink".into(),
                    fallback_snapshot: false,
                },
                None,
            )
            .is_none(),
            "symlinked cached tool image with matching digest must be rejected"
        );

        // NIST FIPS 180-4 known-answer test vector for SHA-256("abc").
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Safe image ID validation rejects traversal & absolute paths.
        assert!(is_safe_image_id(&good_sha));
        assert!(!is_safe_image_id("../outside"));
        assert!(!is_safe_image_id("/etc/passwd"));
        assert!(!is_safe_image_id("sub/file"));
        assert!(!is_safe_image_id(".."));

        // `write_atomic_private` refuses a preexisting symlink at destination.
        let link_dest = tmp.join("link-dest.png");
        std::os::unix::fs::symlink(&outside, &link_dest).unwrap();
        assert!(write_atomic_private(&link_dest, b"overwritten").is_err());
        assert_eq!(fs::read(&outside).unwrap(), good_bytes);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ui_pidfd_signal_gate_handles_sigchld_eintr_echild_and_signal_errors() {
        assert!(!parse_ui_sigchld_ignored("SigIgn:\t0000000000000000\n").unwrap());
        assert!(parse_ui_sigchld_ignored("SigIgn:\t0000000000010000\n").unwrap());
        assert!(parse_ui_sigchld_ignored("Name:\tmissing\n").is_err());

        // ECHILD (ownership lost / not a direct child) -> NotLive, ZERO signals sent!
        let mut sent = 0usize;
        let res = signal_verified_with_ops(
            || Err(rustix::io::Errno::CHILD),
            || {
                sent += 1;
                Ok(())
            },
        );
        assert_eq!(res, Ok(PidfdSignalOutcome::NotLive));
        assert_eq!(sent, 0);

        // EINTR retries waitid, then delivers signal when live.
        let mut calls = 0usize;
        let res = signal_verified_with_ops(
            || {
                calls += 1;
                if calls == 1 {
                    Err(rustix::io::Errno::INTR)
                } else {
                    Ok(None)
                }
            },
            || {
                sent += 1;
                Ok(())
            },
        );
        assert_eq!(res, Ok(PidfdSignalOutcome::Signaled));
        assert_eq!(calls, 2);
        assert_eq!(sent, 1);

        // pidfd_send_signal EPERM surfaces an explicit Err rather than returning Ok.
        let err = signal_verified_with_ops(|| Ok(None), || Err(rustix::io::Errno::PERM));
        assert!(err.is_err());
    }

    #[test]
    fn mouse_sim_isolates_sessions_from_live_and_labels_config_view() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-sim-iso"));
        let state_dir = tmp.join("state");
        ensure_private_dir(&state_dir).unwrap();

        let make_cfg = |sim: bool| RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Direct {
                endpoint: "http://127.0.0.1:9/v1".into(),
                model_lock: tmp.join("lock.json"),
                profile_label: "demo".into(),
            },
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: state_dir.clone(),
            mouse: MouseRunnerConfig {
                url: (!sim).then(|| "http://mouse.local:7421".into()),
                sim,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };

        let ctx = egui::Context::default();
        let mut live = PlaytimeRunner::start(make_cfg(false), Some(ctx.clone()));
        let _ = live.poll(&ctx);
        let live_meta = live.create_session(Some(MotionMode::ReadOnly)).unwrap();
        assert!(
            live.build_config_view()
                .authority_note
                .contains("Live rover")
        );

        let mut sim = PlaytimeRunner::start(make_cfg(true), Some(ctx.clone()));
        let _ = sim.poll(&ctx);
        assert!(
            sim.sessions.is_empty(),
            "sim launch must not auto-load live sessions"
        );
        let view = sim.build_config_view();
        assert_eq!(view.title, "Mouse Sim Chat");
        assert!(view.authority_note.contains("Simulated rover"));
        assert!(!sim.sessions.iter().any(|s| s.id == live_meta.id));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn failed_recovery_rolls_back_playtime_dir_and_keeps_needs_recovery() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(new_unique_id("playtime-recover-fail"));
        ensure_private_dir(&tmp).unwrap();
        let fake_bin = tmp.join("fake-playtime-chat.sh");
        fs::write(
            &fake_bin,
            "#!/usr/bin/env bash\necho 'playtime-chat: recovery requires the original model/workspace/settings' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let lock_file = tmp.join("lock.json");
        fs::write(&lock_file, b"{}").unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Direct {
                endpoint: "http://127.0.0.1:9/v1".into(),
                model_lock: lock_file,
                profile_label: "demo".into(),
            },
            playtime_chat_bin: fake_bin,
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                sim: true,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };

        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let meta = runner.create_session(Some(MotionMode::Armed)).unwrap();
        let sid = meta.id.clone();
        let old_pt = runner.session_dir(&sid).join("playtime");
        ensure_private_dir(&old_pt).unwrap();
        fs::write(old_pt.join("head.json"), b"{}").unwrap();

        runner.dispatch(
            &ctx,
            ChatCommand::RecoverSession {
                session_id: sid.clone(),
            },
        );
        let _ = runner.poll(&ctx);
        runner.dispatch(
            &ctx,
            ChatCommand::SendPrompt {
                session_id: Some(sid.clone()),
                prompt: "Retry".into(),
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finished: Option<ChatTurn> = None;
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::TurnFinished { turn, .. } = ev {
                    finished = Some(turn);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        let turn = finished.expect("failed recovery turn should finish");
        assert_eq!(turn.status, TurnStatus::Failed);
        assert!(turn.needs_recovery);
        let updated = runner.sessions.iter().find(|s| s.id == sid).unwrap();
        assert_eq!(updated.playtime_dir, "playtime");
        assert_eq!(updated.recovery_generation, 0);
        assert!(updated.recover_from_playtime_dir.is_none());
        assert!(updated.needs_recovery);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reducer_extracts_spatial_annotations_for_survey_and_planned_goto() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-spatial".into(),
                prompt: "Survey and plan goto".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::Armed,
            Some(131_072),
            75,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"survey_from_here","arguments":{}}}}}}"#,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"stops_requested":2,"stops_completed":2,"start_pose":{"x_m":0.15,"y_m":-0.2,"heading_deg":10.0},"stops":[{"index":1,"bearing_deg":0.0,"heading_deg":10.0,"forward_clearance_m":0.7,"tof":{"low_cells":12,"drop_cells":0,"nearest_low_mm":340}},{"index":2,"bearing_deg":60.0,"heading_deg":70.0,"forward_clearance_m":1.4,"tof":{"low_cells":0,"drop_cells":0}}]}}}"#,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":2,"kind":{"kind":"tool","data":{"name":"goto","arguments":{"x_m":0.5,"y_m":0.8,"dry_run":true}}}}}}"#,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"dry_run":true,"plan":{"goal_world":[0.5,0.8],"world_waypoints":[[0.2,0.3],[0.5,0.8]]}}}}"#,
        );

        assert_eq!(reducer.turn.tools.len(), 2);
        match reducer.turn.tools[0].spatial.as_ref() {
            Some(MouseSpatialAnnotation::Survey {
                start_x_m,
                start_y_m,
                stops,
                ..
            }) => {
                assert_eq!((*start_x_m, *start_y_m), (0.15, -0.2));
                assert_eq!(stops.len(), 2);
                assert!(stops[0].low_hazard);
                assert_eq!(stops[0].nearest_low_m, Some(0.34));
                assert!(!stops[1].low_hazard);
            }
            other => panic!("expected Survey annotation, got {other:?}"),
        }
        assert_eq!(
            reducer.turn.tools[1].spatial,
            Some(MouseSpatialAnnotation::PlannedRoute {
                label: "goto (preview)".into(),
                dry_run: true,
                world_waypoints: vec![[0.2, 0.3], [0.5, 0.8]],
            })
        );
    }

    #[test]
    fn durable_memory_proposals_confirm_save_forget_fixtures_and_auto_inject() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(new_unique_id("playtime-durable-memory-test"));
        ensure_private_dir(&tmp).unwrap();
        let prompts_log = tmp.join("prompts.log");
        let fake_bin = tmp.join("fake-playtime-chat.sh");
        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
prompt_val=""
mem_val=""
args=("$@")
for ((i=0; i<${{#args[@]}}; i++)); do
  case "${{args[$i]}}" in
    --prompt) prompt_val="${{args[$((i+1))]}}" ;;
    --memory-file) mem_val="${{args[$((i+1))]}}" ;;
  esac
done
printf 'MEM=%s\nPROMPT=%s\n---\n' "$mem_val" "$prompt_val" >> {log:?}
printf '{{"schema_version":1,"event":{{"type":"started","turn":"t1"}}}}\n'
printf '{{"schema_version":1,"event":{{"type":"effect","effect":{{"id":1,"kind":{{"kind":"tool","data":{{"name":"memory","arguments":{{"action":"remember","key":"green_totoro","topic":"object","summary":"Green Totoro plush near carpet seam.","pinned":false}}}}}}}}}}}}\n'
printf '{{"schema_version":1,"event":{{"type":"tool_result","value":{{"ok":true,"pending_confirmation":true,"action":"remember","key":"green_totoro","topic":"object","summary":"Green Totoro plush near carpet seam.","pinned":false,"is_update":false}}}}}}\n'
printf '{{"schema_version":1,"event":{{"type":"chunk","chunk":{{"content":"Queued green_totoro for Confirm & Save."}}}}}}\n'
printf '{{"schema_version":1,"event":{{"type":"stopped","result":{{"reason":"agent_finished","usage":{{"known_generated_tokens":10}}}}}}}}\n'
"#,
            log = prompts_log.to_string_lossy()
        );
        fs::write(&fake_bin, script).unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let lock_file = tmp.join("lock.json");
        fs::write(&lock_file, b"{}").unwrap();

        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Direct {
                endpoint: "http://127.0.0.1:9/v1".into(),
                model_lock: lock_file,
                profile_label: "demo".into(),
            },
            playtime_chat_bin: fake_bin,
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                sim: true,
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };

        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);

        // Load built-in sim room starter fixture.
        runner.dispatch(
            &ctx,
            ChatCommand::LoadMemoryFixture {
                fixture_id: "builtin:sim_room".into(),
            },
        );
        let evs = runner.poll(&ctx);
        assert!(evs.iter().any(|e| matches!(
            e,
            ChatEvent::MemoryUpdated(snap) if snap.entries.iter().any(|m| m.key == "red_low_box")
        )));

        // Turn 1: should auto-inject the fixture and emit a Confirm & Save proposal card.
        runner.dispatch(
            &ctx,
            ChatCommand::SendPrompt {
                session_id: None,
                prompt: "Survey room".into(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut turn1: Option<ChatTurn> = None;
        while Instant::now() < deadline && turn1.is_none() {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::TurnFinished { turn, .. } = ev {
                    turn1 = Some(turn);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        let turn1 = turn1.expect("turn 1 should complete");
        let sid = runner.selected_session.clone().unwrap();
        assert_eq!(turn1.prompt, "Survey room", "UI prompt stays clean");
        assert_eq!(turn1.proposals.len(), 1);
        assert_eq!(turn1.proposals[0].action, "memory_remember");
        let card_id = turn1.proposals[0].id.clone();

        // Confirm & Save persists to memory.json and emits MemoryUpdated.
        runner.dispatch(
            &ctx,
            ChatCommand::ConfirmProposal {
                session_id: sid.clone(),
                turn_id: turn1.id.clone(),
                card_id,
            },
        );
        let evs = runner.poll(&ctx);
        assert!(evs.iter().any(|e| matches!(
            e,
            ChatEvent::ProposalUpdated { card, .. } if card.status == ProposalStatus::Completed
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            ChatEvent::MemoryUpdated(snap) if snap.entries.iter().any(|m| m.key == "green_totoro")
        )));

        // Save custom fixture, wipe all, and verify Turn 2 sends a clear notice.
        runner.dispatch(
            &ctx,
            ChatCommand::SaveMemoryFixture {
                name: "Test Snapshot".into(),
            },
        );
        let _ = runner.poll(&ctx);
        runner.dispatch(&ctx, ChatCommand::WipeMemory);
        let evs = runner.poll(&ctx);
        assert!(evs.iter().any(|e| matches!(
            e,
            ChatEvent::MemoryUpdated(snap) if snap.entries.is_empty() && snap.fixtures.iter().any(|f| f.id == "custom:test_snapshot")
        )));

        runner.dispatch(
            &ctx,
            ChatCommand::SendPrompt {
                session_id: Some(sid),
                prompt: "Second turn after wipe".into(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut turn2: Option<ChatTurn> = None;
        while Instant::now() < deadline && turn2.is_none() {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::TurnFinished { turn, .. } = ev {
                    turn2 = Some(turn);
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(turn2.is_some());

        let log = fs::read_to_string(&prompts_log).unwrap();
        let blocks: Vec<&str> = log.split("---\n").filter(|s| !s.is_empty()).collect();
        assert_eq!(blocks.len(), 2, "log={log}");
        assert!(blocks[0].contains("mouse-sim/memory/memory.json"));
        assert!(blocks[0].contains("[Durable long-term memory"));
        assert!(blocks[0].contains("red_low_box"));
        assert!(blocks[1].contains("cleared or disabled"));
        assert!(blocks[1].contains("Second turn after wipe"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reducer_hides_compaction_summary_chunks_from_assistant_text() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-compact".into(),
                prompt: "Continue exploring".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::Armed,
            Some(131_072),
            75,
        );
        // Compaction model call streams an internal summary that must NOT leak into assistant_text.
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"model","data":{"purpose":"compaction","context_input_bound":99000}}}}}"#,
        );
        reducer.apply_json_line(
            r###"{"schema_version":1,"event":{"type":"chunk","chunk":{"thinking":"internal compaction thoughts","content":"## Task / Goal\n- Internal summary text"}}}"###,
        );
        assert!(reducer.turn.assistant_text.is_empty());
        assert!(reducer.turn.thinking_text.is_empty());
        assert_eq!(reducer.live_status.as_deref(), Some("compacting context"));
        assert_eq!(reducer.compactions, 1);
        assert!(reducer.usage.compacted);

        // Next work model call resumes normal assistant streaming cleanly.
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":2,"kind":{"kind":"model","data":{"purpose":"work","context_input_bound":21000}}}}}"#,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"chunk","chunk":{"thinking":"Checking pose after compaction.","content":"Context compacted — checking clearance now."}}}"#,
        );
        assert_eq!(
            reducer.turn.assistant_text,
            "Context compacted — checking clearance now."
        );
        assert_eq!(
            reducer.turn.thinking_text,
            "Checking pose after compaction."
        );
        assert_eq!(reducer.usage.context_input_tokens, Some(21_000));
    }

    #[test]
    fn reducer_handles_spacewars_screenshot_and_both_proposal_categories() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-sw".into(),
                prompt: "Take a screenshot, bump ship-v2, and trigger duck.".into(),
                ..Default::default()
            },
            ChatPreset::Spacewars,
            MotionMode::ReadOnly,
            Some(131_072),
            75,
        );
        let lines = [
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"spacewars_screenshot","arguments":{}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"source":"simulated","screen":"gameplay","clock_event":"duck","width":320,"height":180,"sha256":"feedface"}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":2,"kind":{"kind":"tool","data":{"name":"training_queue_move","arguments":{"id":20,"direction":"up","steps":1}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":false,"pending_confirmation":true,"vetoed":true,"category":"training_mutation","reason":"training_mutation_requires_confirmation","tool":"training_queue_move","summary":"Move training job #20 up by 1","cli_program":"engine-agent","cli_args":["queue","move","--steps","1","20","up"],"training_remote":"framework.local:7878","display_command":"engine-agent queue move --remote framework.local:7878 --steps 1 20 up"}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":3,"kind":{"kind":"tool","data":{"name":"spacewars_clock_trigger","arguments":{"event":"duck"}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":false,"pending_confirmation":true,"vetoed":true,"category":"app_control","reason":"app_control_disabled","tool":"spacewars_clock_trigger","summary":"Trigger Clock event `duck`","cli_program":"spacewars-cli","cli_args":["clock","trigger","--json","duck"],"display_command":"spacewars-cli clock trigger --json duck"}}}"#,
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":4,"kind":{"kind":"tool","data":{"name":"spacewars_stage_session","arguments":{"request":{"op":"snapshot"}}}}}}}"#,
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"op":"snapshot","sim_tick":60,"sim_seconds":1.0,"snapshot_image":{"width":640,"height":360,"bytes":1234,"sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}}}}"#,
        ];
        let mut hooks = Vec::new();
        for line in lines {
            if let Some(h) = reducer.apply_json_line(line) {
                hooks.push(h);
            }
        }
        assert_eq!(
            hooks,
            vec![
                StreamHook::AttachMouseImages(vec![MouseImageRef {
                    sha256: Some("feedface".into()),
                    ext: "png",
                    label: "Space Wars (gameplay · duck)".into(),
                    fallback_snapshot: false,
                }]),
                StreamHook::AttachMouseImages(vec![MouseImageRef {
                    sha256: Some(
                        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()
                    ),
                    ext: "png",
                    label: "Space Wars stage (tick 60, 1.00s)".into(),
                    fallback_snapshot: false,
                }]),
            ]
        );
        assert_eq!(reducer.turn.proposals.len(), 2);
        assert_eq!(reducer.turn.proposals[0].action, "spacewars_training");
        assert_eq!(reducer.turn.proposals[0].status, ProposalStatus::Pending);
        assert_eq!(reducer.turn.proposals[1].action, "spacewars_app");
        assert_eq!(reducer.turn.proposals[1].status, ProposalStatus::Pending);
    }

    #[test]
    fn toggling_spacewars_authorities_updates_session_in_place_independently() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-sw-toggle"));
        ensure_private_dir(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Spacewars,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig::default(),
            spacewars: SpacewarsRunnerConfig {
                sim: true,
                ..Default::default()
            },
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let original_sid = runner.selected_session.clone().unwrap();
        assert_eq!(runner.spacewars_authority, SpacewarsAuthority::default());

        runner.dispatch(&ctx, ChatCommand::SetSpacewarsTrainingMutations(true));
        let evs = runner.poll(&ctx);
        assert_eq!(runner.sessions.len(), 1);
        assert_eq!(
            runner.selected_session.as_deref(),
            Some(original_sid.as_str())
        );
        assert!(runner.spacewars_authority.training_mutations);
        assert!(!runner.spacewars_authority.app_control);
        assert!(evs.iter().any(|e| matches!(
            e,
            ChatEvent::ConfigUpdated(c) if c.spacewars_authority == Some(SpacewarsAuthority { app_control: false, training_mutations: true })
        )));

        runner.dispatch(&ctx, ChatCommand::SetSpacewarsAppControl(true));
        let _ = runner.poll(&ctx);
        assert!(runner.spacewars_authority.app_control);
        assert!(runner.spacewars_authority.training_mutations);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn confirm_spacewars_proposal_validates_and_runs_cli_commands() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(new_unique_id("playtime-sw-confirm"));
        ensure_private_dir(&tmp).unwrap();
        let log = tmp.join("invoked.log");
        let fake_agent = tmp.join("fake-engine-agent.sh");
        fs::write(
            &fake_agent,
            format!(
                "#!/usr/bin/env bash\necho \"$*\" > {:?}\necho 'Moved job #20 up 1 slot'\n",
                log.to_string_lossy()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_agent, fs::Permissions::from_mode(0o755)).unwrap();

        let sw_cfg = SpacewarsRunnerConfig {
            training_remote: Some("framework.local:7878".into()),
            engine_agent: Some(fake_agent),
            ..Default::default()
        };
        let card = build_spacewars_proposal(
            "t1",
            1,
            "training_queue_move",
            &json!({
                "category": "training_mutation",
                "summary": "Move training job #20 up by 1",
                "cli_program": "engine-agent",
                "cli_args": ["queue", "move", "--steps", "1", "20", "up"],
                "training_remote": "framework.local:7878",
            }),
        )
        .unwrap();
        #[cfg(target_os = "linux")]
        let sup_bin = test_supervisor_bin(&tmp);
        #[cfg(not(target_os = "linux"))]
        let sup_bin = tmp.join("unused-sup");
        let fence = Arc::new(AtomicUsize::new(0));
        let out = execute_spacewars_proposal_with_timeout(
            &tmp.join("missing-chat"),
            &sw_cfg,
            &card,
            &fence,
            Duration::from_secs(10),
            Some(&sup_bin),
        )
        .unwrap();
        assert_eq!(fence.load(Ordering::Acquire), 0);
        assert_eq!(out, "Moved job #20 up 1 slot");
        let argv_logged = fs::read_to_string(&log).unwrap();
        assert_eq!(
            argv_logged.trim(),
            "queue move --remote framework.local:7878 --steps 1 20 up"
        );

        // Scene director proposals (`spacewars-cli scene ...`) are also allowed under `spacewars_app`.
        let fake_cli = tmp.join("fake-spacewars-cli.sh");
        let cli_log = tmp.join("cli-invoked.log");
        fs::write(
            &fake_cli,
            format!(
                "#!/usr/bin/env bash\necho \"$*\" > {:?}\necho '{{\"schema_version\":1,\"actor\":\"clock.duck\"}}'\n",
                cli_log.to_string_lossy()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();
        let sw_cli_cfg = SpacewarsRunnerConfig {
            socket: Some(tmp.join("sw.sock")),
            spacewars_cli: Some(fake_cli),
            ..Default::default()
        };
        let scene_card = build_spacewars_proposal(
            "t2",
            2,
            "spacewars_scene_direct",
            &json!({
                "category": "app_control",
                "summary": "Direct `clock.duck`: go_to(point(12,-30))",
                "cli_program": "spacewars-cli",
                "cli_args": ["scene", "direct", "--json", "--ttl", "6000ms", "--", "clock.duck", "go_to", "point(12,-30)"],
            }),
        )
        .unwrap();
        let scene_out = execute_spacewars_proposal_with_timeout(
            &tmp.join("missing-chat"),
            &sw_cli_cfg,
            &scene_card,
            &fence,
            Duration::from_secs(10),
            Some(&sup_bin),
        )
        .unwrap();
        assert_eq!(fence.load(Ordering::Acquire), 0);
        assert!(scene_out.contains("clock.duck"));
        let cli_logged = fs::read_to_string(&cli_log).unwrap();
        assert!(
            cli_logged
                .contains("scene direct --json --ttl 6000ms -- clock.duck go_to point(12,-30)")
        );

        // Disallowed subcommand must be rejected.
        let mut bad = card;
        bad.payload["cli_args"] = json!(["train", "duck-clock"]);
        assert!(
            execute_spacewars_proposal_with_timeout(
                &tmp.join("missing-chat"),
                &sw_cfg,
                &bad,
                &fence,
                Duration::from_secs(10),
                Some(&sup_bin),
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn scratch_run_and_set_display_bitmap_attach_inline_previews_and_summaries() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-scratch".into(),
                prompt: "Draw an icon and show it on the OLED".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::ReadOnly,
            Some(131_072),
            75,
        );
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"scratch_run","arguments":{"code":"print(1)","preview_images":["art.png"]}}}}}}"#
            )
            .is_none());
        let hook = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"runtime":"scratchpad-bwrap-python-v1","exit_code":0,"duration_ms":48,"stdout":"ok\n","stderr":"","files":[{"path":"art.png","bytes":210}],"preview_images":[{"path":"art.png","width":128,"height":32,"bytes":210,"ext":"png","sha256":"11223344"}]}}}"#,
        );
        assert_eq!(
            hook,
            Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                sha256: Some("11223344".into()),
                ext: "png",
                label: "Scratch: art.png".into(),
                fallback_snapshot: false,
            }]))
        );
        assert_eq!(
            reducer.turn.tools[0].summary.as_deref(),
            Some("python · exit 0 · 48 ms · 1 preview(s)")
        );

        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":2,"kind":{"kind":"tool","data":{"name":"set_display","arguments":{"bitmap_file":"art.png"}}}}}}"#
            )
            .is_none());
        let hook2 = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"oled":{"custom_bitmap":true},"bitmap":{"width":128,"height":32},"oled_preview_sha256":"55667788"}}}"#,
        );
        assert_eq!(
            hook2,
            Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                sha256: Some("55667788".into()),
                ext: "png",
                label: "OLED bitmap (128×32)".into(),
                fallback_snapshot: false,
            }]))
        );
        assert_eq!(
            reducer.turn.tools[1].summary.as_deref(),
            Some("OLED (128×32 bitmap)")
        );
    }

    #[test]
    fn scratch_commands_list_preview_and_clear_session_work_files() {
        let tmp = std::env::temp_dir().join(format!(
            "playtime-chat-ui-scratch-cmds-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                url: Some("http://127.0.0.1:7421".into()),
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);

        let sid = runner.selected_session.clone().expect("selected session");
        let root = runner.session_scratch_root(&sid).expect("scratch root");
        fs::create_dir_all(root.join("work")).unwrap();
        fs::create_dir_all(root.join("in")).unwrap();
        fs::write(root.join("work/draw.py"), "print('hi')\n").unwrap();
        fs::write(root.join("in/vitals.json"), "{}").unwrap();

        runner.dispatch(
            &ctx,
            ChatCommand::ReadScratchFile {
                session_id: sid.clone(),
                path: "draw.py".into(),
            },
        );
        let events = runner.poll(&ctx);
        assert!(events.iter().any(|e| matches!(
            e,
            ChatEvent::ScratchUpdated(s)
                if s.files.len() == 1
                    && s.input_files.len() == 1
                    && s.preview_path.as_deref() == Some("draw.py")
                    && s.preview_content.as_deref() == Some("print('hi')\n")
        )));

        runner.dispatch(&ctx, ChatCommand::ClearScratch { session_id: sid });
        let events = runner.poll(&ctx);
        assert!(!root.join("work/draw.py").exists());
        assert!(
            root.join("in/vitals.json").exists(),
            "clear must preserve /in"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            ChatEvent::ScratchUpdated(s) if s.files.is_empty() && s.input_files.len() == 1
        )));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn look_after_recall_view_and_sector_survey_attach_inline_previews_and_summaries() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-spatial".into(),
                prompt: "Pivot, peek sector, and recall Totoro".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::Armed,
            Some(131_072),
            75,
        );

        // 1. step with look_after=true attaches post-move frame inline.
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"step","arguments":{"kind":"pivot","angle_deg":30,"look_after":true}}}}}}"#
            )
            .is_none());
        let hook1 = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"step_id":7,"forward_clearance_m":0.78,"look_after":{"ok":true,"view_id":"v2","sha256":"aabbccdd","ext":"jpg"}}}}"#,
        );
        assert_eq!(
            hook1,
            Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                sha256: Some("aabbccdd".into()),
                ext: "jpg",
                label: "After step (v2)".into(),
                fallback_snapshot: false,
            }]))
        );
        assert_eq!(
            reducer.turn.tools[0].summary.as_deref(),
            Some("clr 0.78 m · +look (v2)")
        );

        // 2. recall_view list vs recall photo.
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":2,"kind":{"kind":"tool","data":{"name":"recall_view","arguments":{}}}}}}"#
            )
            .is_none());
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"mode":"list","total_views":3,"views":[]}}}"#
            )
            .is_none());
        assert_eq!(
            reducer.turn.tools[1].summary.as_deref(),
            Some("3 saved view(s)")
        );

        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":3,"kind":{"kind":"tool","data":{"name":"recall_view","arguments":{"landmark":"totoro"}}}}}}"#
            )
            .is_none());
        let hook3 = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"mode":"recall","view_id":"v1","label":"Fixed front camera","landmarks":["totoro"],"sha256":"deadbeef","ext":"jpg"}}}"#,
        );
        assert_eq!(
            hook3,
            Some(StreamHook::AttachMouseImages(vec![MouseImageRef {
                sha256: Some("deadbeef".into()),
                ext: "jpg",
                label: "Recalled v1 · Fixed front camera".into(),
                fallback_snapshot: false,
            }]))
        );
        assert_eq!(
            reducer.turn.tools[2].summary.as_deref(),
            Some("recalled v1 · totoro")
        );

        // 3. sector survey attaches Sector labels.
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":4,"kind":{"kind":"tool","data":{"name":"survey_from_here","arguments":{"angles_deg":[-45,0,45]}}}}}}"#
            )
            .is_none());
        let hook4 = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"mode":"sector","stops_completed":3,"stops_requested":3,"panorama_sha256":"1111","depth_ring_sha256":"2222","low_hazards":[]}}}"#,
        );
        assert_eq!(
            hook4,
            Some(StreamHook::AttachMouseImages(vec![
                MouseImageRef {
                    sha256: Some("1111".into()),
                    ext: "jpg",
                    label: "Sector Survey Panorama (3/3 stops)".into(),
                    fallback_snapshot: false,
                },
                MouseImageRef {
                    sha256: Some("2222".into()),
                    ext: "png",
                    label: "Sector Depth + LiDAR Ring (3/3 stops)".into(),
                    fallback_snapshot: false,
                },
            ]))
        );
        assert_eq!(
            reducer.turn.tools[3].summary.as_deref(),
            Some("3/3 stops · sector pano + depth")
        );

        // 4. Oversized get_map_image (>1600 chars) still preserves untruncated TurnTelemetry.
        assert!(reducer
            .apply_json_line(
                r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":5,"kind":{"kind":"tool","data":{"name":"get_map_image","arguments":{}}}}}}"#
            )
            .is_none());
        let big_pad = "x".repeat(2200);
        let map_line = serde_json::json!({
            "schema_version": 1,
            "event": {
                "type": "tool_result",
                "value": {
                    "ok": true,
                    "body": {
                        "battery_v": 12.04,
                        "soc_pct": 91.2,
                        "tether_state": "unknown",
                        "motion_armed": false,
                        "padding": big_pad
                    },
                    "space": {
                        "revision": 321,
                        "pose": {"x_m": 0.125, "y_m": -0.35, "heading_deg": 42.5}
                    }
                }
            }
        })
        .to_string();
        assert!(reducer.apply_json_line(&map_line).is_none());
        let tel = reducer
            .turn
            .telemetry
            .as_ref()
            .expect("untruncated telemetry");
        assert_eq!(tel.x_m, Some(0.125));
        assert_eq!(tel.y_m, Some(-0.35));
        assert_eq!(tel.heading_deg, Some(42.5));
        assert_eq!(tel.battery_v, Some(12.04));
        assert_eq!(tel.soc_pct, Some(91.2));
        assert_eq!(tel.tether_state.as_deref(), Some("unknown"));
        assert_eq!(tel.motion_armed, Some(false));
    }

    #[test]
    fn explorer_behavior_runs_phases_persists_journal_and_supports_clear() {
        let tmp = std::env::temp_dir().join(format!(
            "playtime-chat-ui-explorer-demo-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                url: Some("http://127.0.0.1:7421".into()),
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let sid = runner.selected_session.clone().expect("selected session");

        runner.dispatch(
            &ctx,
            ChatCommand::StartBehavior {
                session_id: Some(sid.clone()),
                behavior: crate::autonomy::BehaviorId::Explorer,
                max_stops: 1,
                return_home: false,
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut completed = false;
        let mut journal_entries = 0usize;
        while Instant::now() < deadline && !completed {
            for ev in runner.poll(&ctx) {
                match ev {
                    ChatEvent::MissionUpdated(snap) if snap.status == MissionStatus::Completed => {
                        completed = true;
                    }
                    ChatEvent::JournalUpdated(j) => {
                        journal_entries = j.entries.len();
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(completed, "expected Explorer demo run to reach Completed");
        assert_eq!(journal_entries, 1, "expected 1 journal entry recorded");
        let jdir = runner.session_journal_dir(&sid);
        assert!(JournalStore::json_path(&jdir).is_file());
        assert!(JournalStore::markdown_path(&jdir).is_file());
        assert!(MissionState::path_in_journal(&jdir).is_file());

        runner.dispatch(&ctx, ChatCommand::ClearJournal { session_id: sid });
        let events = runner.poll(&ctx);
        assert!(events.iter().any(|e| matches!(
            e,
            ChatEvent::JournalUpdated(j) if j.entries.is_empty()
        )));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn confirm_unplugged_and_clear_pins_dispatch_http_requests_and_update_state() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let mut tether_calls = 0u8;
            for _ in 0..3 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let (status, body) = if first.starts_with("POST /tether ") {
                    tether_calls += 1;
                    if tether_calls == 1 {
                        (
                            "409 Conflict",
                            r#"{"error":"charger detected; unplug AC cord first"}"#,
                        )
                    } else {
                        assert!(
                            req.contains("\"disconnected\""),
                            "expected disconnected body: {req}"
                        );
                        ("200 OK", r#"{"ok":true,"tether_state":"disconnected"}"#)
                    }
                } else if first.starts_with("DELETE /landmarks?all=1 ") {
                    ("200 OK", r#"{"ok":true,"removed":3,"landmarks":[]}"#)
                } else {
                    ("404 Not Found", r#"{"error":"unexpected"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let tmp = std::env::temp_dir().join(format!(
            "playtime-chat-ui-tether-pins-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                url: Some(format!("http://{addr}")),
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);

        // 1. 409 Conflict surfaces safety error and does NOT emit RoverTetherState("disconnected").
        runner.dispatch(&ctx, ChatCommand::ConfirmRoverUnplugged);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_err = false;
        let mut saw_unplugged = false;
        while Instant::now() < deadline && !saw_err {
            for ev in runner.poll(&ctx) {
                match ev {
                    ChatEvent::Error(Some(e)) if e.contains("unplug AC cord") => saw_err = true,
                    ChatEvent::RoverTetherState(Some(s)) if s == "disconnected" => {
                        saw_unplugged = true;
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_err, "expected 409 safety refusal error");
        assert!(!saw_unplugged, "409 must not mark tether disconnected");

        // 2. 200 OK updates RoverTetherState("disconnected") and shows status banner.
        runner.dispatch(&ctx, ChatCommand::ConfirmRoverUnplugged);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_banner = false;
        while Instant::now() < deadline && (!saw_unplugged || !saw_banner) {
            for ev in runner.poll(&ctx) {
                match ev {
                    ChatEvent::RoverTetherState(Some(s)) if s == "disconnected" => {
                        saw_unplugged = true;
                    }
                    ChatEvent::StatusBanner(Some(b)) if b.contains("confirmed unplugged") => {
                        saw_banner = true;
                    }
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_unplugged && saw_banner);

        // 3. Clear Pins sends DELETE /landmarks?all=1 and reports count.
        runner.dispatch(&ctx, ChatCommand::ClearRoverPins);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_cleared = false;
        while Instant::now() < deadline && !saw_cleared {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::StatusBanner(Some(b)) = ev
                    && b.contains("Cleared 3 rover landmark pin(s)")
                {
                    saw_cleared = true;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_cleared);

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn power_off_proposal_and_command_post_confirmed_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_bg = std::sync::Arc::clone(&seen_bodies);
        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("POST /shutdown "), "{req}");
                let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);
                seen_bg.lock().unwrap().push(body.to_owned());
                let resp_body =
                    r#"{"ok":true,"shutting_down":true,"message":"Powering off Pi cleanly."}"#;
                let resp = format!(
                    "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        // 1. Proposal built from power_off tool result executes POST /shutdown {confirm:true}.
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-off".into(),
                prompt: "power down".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::ReadOnly,
            None,
            85,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"power_off","arguments":{"reason":"done for today"}}}}}}"#,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"pending_confirmation":true,"action":"power_off","reason":"done for today"}}}"#,
        );
        assert_eq!(reducer.turn.proposals.len(), 1);
        let card = &reducer.turn.proposals[0];
        assert_eq!(card.action, "power_off");
        let exec_res = execute_mouse_proposal(&format!("http://{addr}"), card).unwrap();
        assert_eq!(exec_res, "Powering off Pi cleanly.");

        // 2. Direct ChatCommand::PowerOffRover also sends POST /shutdown {confirm:true}.
        let tmp =
            std::env::temp_dir().join(format!("playtime-chat-ui-power-off-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig {
                url: Some(format!("http://{addr}")),
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        runner.dispatch(&ctx, ChatCommand::PowerOffRover);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_banner = false;
        while Instant::now() < deadline && !saw_banner {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::StatusBanner(Some(b)) = ev
                    && b.contains("Powering off Pi cleanly.")
                {
                    saw_banner = true;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_banner);

        srv.join().unwrap();
        let bodies = seen_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let b0: Value = serde_json::from_str(&bodies[0]).unwrap();
        let b1: Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(b0["confirm"], true);
        assert_eq!(b0["reason"], "done for today");
        assert_eq!(b1["confirm"], true);
        assert_eq!(b1["reason"], "operator_chat_ui");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ui_unresolved_child_fence_blocks_overlapping_turns_and_recovery_until_reaped() {
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-ui-fence"));
        ensure_private_dir(&tmp).unwrap();
        let cfg = RunnerConfig {
            preset: ChatPreset::Spacewars,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig::default(),
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let meta = runner.create_session(None).unwrap();
        let sid = meta.id.clone();

        // Simulate an unresolved child owning this session's fence.
        let fence = runner.session_fence(&sid);
        fence.fetch_add(1, Ordering::AcqRel);
        assert!(runner.has_unresolved_child(&sid));

        // 1. Starting a new turn MUST be blocked while the fence is elevated.
        runner.start_turn(&ctx, Some(sid.clone()), "Hello".into());
        assert!(
            runner.active_turn.is_none(),
            "B1.4c: start_turn must not launch while unresolved child fence is active"
        );
        let events = runner.poll(&ctx);
        assert!(events.iter().any(|ev| matches!(
            ev,
            ChatEvent::Error(Some(msg)) if msg.contains("still exiting")
        )));

        // 2. Recovering the session MUST also be blocked while the fence is elevated.
        runner.recover_session(&sid);
        let events2 = runner.poll(&ctx);
        assert!(events2.iter().any(|ev| matches!(
            ev,
            ChatEvent::Error(Some(msg)) if msg.contains("Cannot recover session")
        )));

        // 3. Clearing the fence allows normal turns to proceed again.
        fence.fetch_sub(1, Ordering::AcqRel);
        assert!(!runner.has_unresolved_child(&sid));
        runner.start_turn(&ctx, Some(sid), "Hello after cleanup".into());
        assert!(runner.active_turn.is_some());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ui_reaper_step_keeps_fence_elevated_on_wait_errors_and_clears_only_on_confirmed_exit() {
        use std::os::unix::process::ExitStatusExt;

        // B3: Exercise the REAL `reap_step_with_fence` transition with injected outcomes.
        let fence = AtomicUsize::new(1);

        // Still running: retained, fence stays 1.
        assert!(reap_step_with_fence(Ok(None), Some(&fence)));
        assert_eq!(fence.load(Ordering::Acquire), 1);

        // Interrupted (EINTR): retained, fence stays 1.
        assert!(reap_step_with_fence(
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Some(&fence)
        ));
        assert_eq!(fence.load(Ordering::Acquire), 1);

        // Non-retryable error (EPERM / ECHILD): removed from polling, fence STAYS 1 (fail-closed)!
        assert!(!reap_step_with_fence(
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            Some(&fence)
        ));
        assert_eq!(
            fence.load(Ordering::Acquire),
            1,
            "B3 regression: non-retryable wait error must NOT clear session fence"
        );

        // Confirmed exit (Ok(Some(status))): removed from polling, fence decrements to 0!
        assert!(!reap_step_with_fence(
            Ok(Some(std::process::ExitStatus::from_raw(0))),
            Some(&fence)
        ));
        assert_eq!(fence.load(Ordering::Acquire), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ui_turn_completes_promptly_when_descendant_inherits_stdout_pipe() {
        use std::os::unix::fs::PermissionsExt;

        // B2: Fake `playtime-chat` emits a terminal assistant event, spawns a
        // 1.8-second helper inheriting stdout, and exits immediately. The UI turn
        // must finish promptly (~200ms drain, NOT 1.8s!) and reap the leader.
        let tmp = std::env::temp_dir().join(new_unique_id("playtime-ui-b2-pipe"));
        ensure_private_dir(&tmp).unwrap();
        let fake_chat = tmp.join("fake-chat-inherited-pipe.py");
        let script = r#"#!/usr/bin/env python3
import json, subprocess, sys
subprocess.Popen([sys.executable, "-c", "import time; time.sleep(1.8)"])
print(json.dumps({"schema_version": 1, "event": {"type": "chunk", "chunk": {"content": "Done cleanly."}}}), flush=True)
print(json.dumps({"schema_version": 1, "event": {"type": "stopped", "result": {"reason": "agent_finished"}}}), flush=True)
sys.exit(0)
"#;
        fs::write(&fake_chat, script).unwrap();
        fs::set_permissions(&fake_chat, fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = RunnerConfig {
            preset: ChatPreset::Spacewars,
            endpoint_source: EndpointSource::Direct {
                endpoint: "http://127.0.0.1:1".into(),
                model_lock: tmp.join("lock.json"),
                profile_label: "test".into(),
            },
            playtime_chat_bin: fake_chat,
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig::default(),
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let meta = runner.create_session(None).unwrap();
        let sid = meta.id.clone();

        let started = Instant::now();
        runner.start_turn(&ctx, Some(sid.clone()), "Run test".into());
        let mut finished: Option<ChatTurn> = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.poll(&ctx) {
                if let ChatEvent::TurnFinished { turn, .. } = ev {
                    finished = Some(turn);
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        let elapsed = started.elapsed();
        let turn = finished.expect("B2: turn must finish promptly despite inherited stdout helper");
        assert!(
            elapsed < Duration::from_millis(900),
            "B2 regression: turn hung waiting for 1.8s inherited-pipe helper ({elapsed:?})"
        );
        assert_eq!(turn.status, TurnStatus::Completed);
        assert!(!runner.has_unresolved_child(&sid));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(target_os = "linux")]
    fn test_supervisor_bin(tmp: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        resolve_ui_stage_supervisor_bin(&tmp.join("missing")).unwrap_or_else(|_| {
            let mock_sup = tmp.join("mock-stage-supervisor.py");
            let mock_src = r#"#!/usr/bin/env python3
import ctypes, json, os, select, signal, socket, subprocess, sys, time
PR_SET_CHILD_SUBREAPER = 36
ctypes.CDLL("libc.so.6").prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)
args = sys.argv[1:]
sock_path = args[args.index("--control-sock") + 1]
sep = args.index("--")
cmd = args[sep + 1:]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL)
s.sendall(b'{"event":"ready"}\n')
while True:
    if p.poll() is not None:
        break
    r, _, _ = select.select([s], [], [], 0.02)
    if r:
        data = s.recv(64)
        if not data or b"terminate" in data:
            break
# Kill all kernel-verified direct + adopted descendants via pidfd until ECHILD.
def kill_all_children():
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        fd = None
        try:
            fd = os.pidfd_open(pid, 0)
            res = os.waitid(os.P_PIDFD, fd, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            if res is None:
                signal.pidfd_send_signal(fd, signal.SIGKILL)
        except OSError:
            pass
        finally:
            if fd is not None:
                os.close(fd)
deadline = time.time() + 5.0
confirmed = False
exit_code = p.poll()
while time.time() < deadline:
    kill_all_children()
    try:
        wpid, wst = os.waitpid(-1, os.WNOHANG)
        if wpid == p.pid and exit_code is None:
            exit_code = os.waitstatus_to_exitcode(wst) if hasattr(os, "waitstatus_to_exitcode") else -1
        if wpid == 0:
            time.sleep(0.02)
    except ChildProcessError:
        confirmed = True
        break
s.sendall((json.dumps({"event": "cleaned", "confirmed": confirmed, "exit_code": exit_code}) + "\n").encode())
s.close()
sys.exit(0 if confirmed else 1)
"#;
            fs::write(&mock_sup, mock_src).unwrap();
            fs::set_permissions(&mock_sup, fs::Permissions::from_mode(0o755)).unwrap();
            mock_sup
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ui_supervised_confirmed_command_kills_detached_grandchild_and_enforces_session_fence() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(new_unique_id("playtime-ui-b4-sup"));
        ensure_private_dir(&tmp).unwrap();

        let sup_bin = test_supervisor_bin(&tmp);

        // Detached setsid() grandchild ignoring SIGTERM!
        let gc_pid_file = tmp.join("gc.pid");
        let fake_cli = tmp.join("fake-spacewars-cli.py");
        let cli_src = r#"#!/usr/bin/env python3
import os, signal, subprocess, sys, time
gc = subprocess.Popen(
    [sys.executable, "-c", "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)"],
    start_new_session=True,
    stdin=subprocess.DEVNULL,
)
tmp = __PID__ + ".tmp"
with open(tmp, "w") as f:
    f.write(f"{gc.pid}\n")
os.replace(tmp, __PID__)
time.sleep(30)
"#
        .replace(
            "__PID__",
            &serde_json::to_string(&gc_pid_file.to_string_lossy().as_ref()).unwrap(),
        );
        fs::write(&fake_cli, cli_src).unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();

        let sw_cfg = SpacewarsRunnerConfig {
            spacewars_cli: Some(fake_cli),
            socket: Some(tmp.join("unused.sock")),
            ..Default::default()
        };
        let card = build_spacewars_proposal(
            "t-b4",
            1,
            "spacewars_clock_trigger",
            &json!({
                "category": "app_control",
                "summary": "Trigger duck",
                "cli_program": "spacewars-cli",
                "cli_args": ["clock", "trigger", "duck"],
            }),
        )
        .unwrap();
        let fence = Arc::new(AtomicUsize::new(0));
        let err = execute_spacewars_proposal_with_timeout(
            &tmp.join("missing-chat"),
            &sw_cfg,
            &card,
            &fence,
            Duration::from_millis(600),
            Some(&sup_bin),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        // Confirmed ECHILD cleanup must release the session fence back to 0!
        assert_eq!(fence.load(Ordering::Acquire), 0);

        let gc_pid: i32 = fs::read_to_string(&gc_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let dead_by = Instant::now() + Duration::from_secs(2);
        let mut dead = false;
        while Instant::now() < dead_by {
            if !Path::new(&format!("/proc/{gc_pid}")).exists() {
                dead = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dead,
            "B4 regression: detached SIGTERM-ignoring grandchild {gc_pid} survived confirmed UI timeout"
        );

        // Also verify `handle_proposal_confirm` refuses dispatch while session fence > 0.
        let cfg = RunnerConfig {
            preset: ChatPreset::Spacewars,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: tmp.clone(),
            state_dir: tmp.join("state"),
            mouse: MouseRunnerConfig::default(),
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let ctx = egui::Context::default();
        let mut runner = PlaytimeRunner::start(cfg, Some(ctx.clone()));
        let _ = runner.poll(&ctx);
        let meta = runner.create_session(None).unwrap();
        let sid = meta.id.clone();
        let sess_fence = runner.session_fence(&sid);
        sess_fence.fetch_add(1, Ordering::AcqRel);
        runner.handle_proposal_confirm(&ctx, sid.clone(), "turn-1".into(), "card-1".into());
        let events = runner.poll(&ctx);
        assert!(events.iter().any(|ev| matches!(
            ev,
            ChatEvent::Error(Some(msg)) if msg.contains("still exiting")
        )));
        sess_fence.fetch_sub(1, Ordering::AcqRel);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pmttm_inspect_bed_proposal_arms_and_posts_inspect_bed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<std::sync::Mutex<Vec<(String, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("").to_owned();
                let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
                let resp_body = if first_line.starts_with("POST /api/v1/safety ") {
                    r#"{"armed":true,"bed_clear_confirmed_at_ms":null}"#
                } else {
                    r#"{"ok":true,"message":"started zero-heat bed inspection (/usb/pmttm_inspect_bed.gcode)"}"#
                };
                seen_bg.lock().unwrap().push((first_line, body));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-inspect".into(),
                prompt: "move gantry out of the way".into(),
                ..Default::default()
            },
            ChatPreset::Pmttm,
            MotionMode::ReadOnly,
            None,
            85,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"inspect_bed","arguments":{"target_z":140.0,"rationale":"Clear gantry to inspect PEI sheet"}}}}}}"#,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":false,"pending_confirmation":true,"reason":"print_control_disabled","action":"inspect_bed","target_z":140.0,"rationale":"Clear gantry to inspect PEI sheet"}}}"#,
        );
        assert_eq!(reducer.turn.proposals.len(), 1);
        let card = &reducer.turn.proposals[0];
        assert_eq!(card.action, "pmttm_inspect_bed");
        assert_eq!(card.label, "Inspect bed (clear gantry view)");
        let msg = execute_pmttm_proposal(&format!("http://{addr}"), card).unwrap();
        assert!(msg.contains("zero-heat bed inspection"));

        srv.join().unwrap();
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].0.starts_with("POST /api/v1/safety "));
        assert_eq!(
            serde_json::from_str::<Value>(&reqs[0].1).unwrap()["armed"],
            true
        );
        assert!(reqs[1].0.starts_with("POST /api/v1/inspect-bed "));
        assert_eq!(
            serde_json::from_str::<Value>(&reqs[1].1).unwrap()["target_z"],
            140.0
        );
    }

    #[test]
    fn mouse_look_arena_attaches_inline_image_and_forwards_arena_cam_arg() {
        let mut reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-arena".into(),
                prompt: "check arena cam".into(),
                ..Default::default()
            },
            ChatPreset::Mouse,
            MotionMode::ReadOnly,
            None,
            85,
        );
        reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"look_arena","arguments":{}}}}}}"#,
        );
        let hook = reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"source":"arena_camera","width":1280,"height":720,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#,
        );
        match hook {
            Some(StreamHook::AttachMouseImages(refs)) => {
                assert_eq!(refs.len(), 1);
                assert_eq!(refs[0].ext, "jpg");
                assert_eq!(refs[0].label, "Arena camera (overhead)");
                assert_eq!(
                    refs[0].sha256.as_deref(),
                    Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                );
            }
            other => panic!("expected AttachMouseImages hook, got {other:?}"),
        }

        // Negative preset check: Pmttm preset must not attach Mouse look_arena images.
        let mut pmttm_reducer = TurnStreamReducer::new(
            ChatTurn {
                id: "t-pmttm-arena".into(),
                prompt: "check".into(),
                ..Default::default()
            },
            ChatPreset::Pmttm,
            MotionMode::ReadOnly,
            None,
            85,
        );
        pmttm_reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"effect","effect":{"id":1,"kind":{"kind":"tool","data":{"name":"look_arena","arguments":{}}}}}}"#,
        );
        let pmttm_hook = pmttm_reducer.apply_json_line(
            r#"{"schema_version":1,"event":{"type":"tool_result","value":{"ok":true,"source":"arena_camera","width":1280,"height":720,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#,
        );
        assert!(
            pmttm_hook.is_none(),
            "Pmttm reducer must ignore Mouse look_arena tool results"
        );

        let cfg = RunnerConfig {
            preset: ChatPreset::Mouse,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: PathBuf::from("playtime-chat"),
            workspace: PathBuf::from("."),
            state_dir: PathBuf::from("."),
            mouse: MouseRunnerConfig {
                url: Some("http://mouse.local:7421".into()),
                arena_cam: Some("http://127.0.0.1:41234".into()),
                ..Default::default()
            },
            spacewars: SpacewarsRunnerConfig::default(),
            extra_args: Vec::new(),
            show_close_button: false,
        };
        let mut cmd = Command::new("playtime-chat");
        append_preset_args(
            &mut cmd,
            &cfg,
            MotionMode::ReadOnly,
            SpacewarsAuthority::default(),
            Path::new("/tmp/mouse-notes.md"),
            None,
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = args
            .iter()
            .position(|a| a == "--arena-cam")
            .expect("expected --arena-cam flag");
        assert_eq!(
            args.get(pos + 1).map(String::as_str),
            Some("http://127.0.0.1:41234")
        );
    }

    #[test]
    fn spacewars_scene_cue_proposal_distinguishes_interrupt_speech_and_exposes_all_beats() {
        let make_beats = |last_line: &str| -> Vec<Value> {
            (0..8)
                .map(|i| {
                    json!({
                        "type": "say",
                        "actor": "clock.duck",
                        "text": if i == 7 {
                            last_line.to_owned()
                        } else {
                            format!("Beat {i} dramatic stage narration line padded cleanly so the complete serialized JSON cue easily exceeds the 1,600-character detail clipping threshold.")
                        },
                        "voice": "espeak:en-us"
                    })
                })
                .collect()
        };
        let cue_keep = json!({
            "beats": make_beats("Final beat alpha"),
            "interrupt_speech": false
        });
        let cue_interrupt = json!({
            "beats": make_beats("Final beat alpha"),
            "interrupt_speech": true
        });
        let cue_diff_last = json!({
            "beats": make_beats("Final beat OMEGA"),
            "interrupt_speech": false
        });
        let make_card = |cue: &Value| {
            let cue_json = serde_json::to_string(cue).unwrap();
            assert!(cue_json.len() > 1600);
            build_spacewars_proposal(
                "t-cue",
                1,
                "spacewars_scene_cue",
                &json!({
                    "category": "app_control",
                    "summary": "Apply live scene cue (8 beats)",
                    "cli_program": "spacewars-cli",
                    "cli_args": ["scene", "cue", "--json", "--json-input", cue_json],
                }),
            )
            .unwrap()
        };
        let card_keep = make_card(&cue_keep);
        let card_interrupt = make_card(&cue_interrupt);
        let card_diff_last = make_card(&cue_diff_last);

        // B3: Two 8-beat cues differing ONLY in `interrupt_speech` are visibly distinct
        // across label, fields, effects, and complete untruncated detail payload!
        assert_ne!(card_keep.label, card_interrupt.label);
        assert!(card_interrupt.label.contains("INTERRUPT SPEECH"));
        assert_ne!(card_keep.fields, card_interrupt.fields);
        assert_ne!(card_keep.effects, card_interrupt.effects);
        assert!(
            card_interrupt
                .effects
                .iter()
                .any(|e| e.contains("Interrupts active"))
        );
        assert_eq!(card_keep.effects.len(), 9); // 1 generic + 8 beats
        assert_ne!(card_keep.effects, card_diff_last.effects);
        assert!(
            card_diff_last
                .effects
                .last()
                .unwrap()
                .contains("Final beat OMEGA")
        );
        assert!(card_interrupt.detail.as_deref().is_some_and(|d| {
            d.contains("\"interrupt_speech\": true") && d.contains("Final beat alpha")
        }));
    }
}
