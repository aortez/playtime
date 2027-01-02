//! Space Wars runtime (`spacewars-cli`) and headless training (`engine-agent`)
//! operator adapter (`ToolProfile::SpacewarsV1`) for Playtime's compacting
//! conversation harness.
//!
//! Two independent operator toggles govern side-effecting tools:
//! - `allow_app_control` (default `false`): live Space Wars UI, Clock, pause,
//!   and virtual controller input actions.
//! - `allow_training_mutations` (default `false`): remote trainer queue edits
//!   (enqueue, reorder, pause/resume/remove, flow control, schedule).
//!
//! Neither toggle is included in `binding()` or `inventory()` so operators can
//! flip either gate mid-session in `playtime-chat-ui` without invalidating
//! conversation history or session fingerprints.

use crate::{Result, runtime::Effects};
use playtime_engine::{Effect, EffectKind, ImageAttachment, Outcome, ToolRequest};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
#[cfg(not(target_os = "linux"))]
use tokio::process::Command;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const PROFILE: &str = "spacewars-v1";
const MAX_NOTES_BYTES: usize = 16 * 1024;
const MAX_STDOUT_BYTES: usize = 128 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_STAGE_SESSION_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_STAGE_SNAPSHOT_PNG_BYTES: usize = playtime_engine::media::MAX_IMAGE_BYTES;
const STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES: usize = 7200;
const STAGE_HISTORY_TAIL_KEEP: usize = 12;
const STAGE_COMPLETED_LEASES_KEEP: usize = 4;
const STAGE_BOOKMARKS_TAIL_KEEP: usize = 8;
const STAGE_SUPERVISOR_BIN_ENV: &str = "PLAYTIME_STAGE_SUPERVISOR_BIN";
const DEFAULT_CONTROL_SOCKET: &str = "/tmp/spacewars-control.sock";

const CLOCK_EVENTS: &[&str] = &[
    "falling",
    "color-cycle",
    "meltdown",
    "duck",
    "marquee",
    "digit-slide",
    "rain",
    "crow",
    "explosion",
    "aquarium",
    "cell-swap",
    "grass",
    "slot-machine",
    "spider",
    "coins",
    "tanks",
    "chess",
    "snow",
    "evergreen",
    "cocoa",
    "life",
    "santa",
    "new-year",
    "counting-sheep",
    "calendar",
    "night-sky",
];

#[derive(Clone, Debug)]
pub enum SpacewarsTarget {
    Live {
        socket: PathBuf,
        training_remote: Option<String>,
        spacewars_cli: PathBuf,
        engine_agent: PathBuf,
        engine_client: PathBuf,
        film_dir: Option<PathBuf>,
    },
    Simulated,
}

impl SpacewarsTarget {
    pub fn live(
        socket: Option<PathBuf>,
        training_remote: Option<String>,
        spacewars_cli: Option<PathBuf>,
        engine_agent: Option<PathBuf>,
        engine_client: Option<PathBuf>,
        film_dir: Option<PathBuf>,
    ) -> Self {
        let socket = socket
            .or_else(|| std::env::var_os("SPACEWARS_CONTROL_SOCKET").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CONTROL_SOCKET));
        let training_remote = training_remote.or_else(|| {
            std::env::var("SPACEWARS_TRAINING_REMOTE")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
        let film_dir = film_dir.or_else(|| {
            std::env::var_os("SPACEWARS_FILM_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
        Self::Live {
            socket,
            training_remote,
            spacewars_cli: resolve_helper_bin(spacewars_cli, "SPACEWARS_CLI_BIN", "spacewars-cli"),
            engine_agent: resolve_helper_bin(
                engine_agent,
                "SPACEWARS_ENGINE_AGENT_BIN",
                "engine-agent",
            ),
            engine_client: resolve_helper_bin(
                engine_client,
                "SPACEWARS_ENGINE_CLIENT_BIN",
                "engine-client",
            ),
            film_dir,
        }
    }
}

pub fn resolve_helper_bin(explicit: Option<PathBuf>, env_var: &str, name: &str) -> PathBuf {
    if let Some(path) = explicit {
        return path;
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

#[derive(Clone, Debug)]
struct SimJob {
    id: u64,
    name: String,
    recipe: String,
    status: String,
    generations_done: u64,
    generations_target: u64,
}

#[derive(Clone, Debug)]
struct SimLease {
    lease_id: u64,
    directive: String,
    target: String,
    status: String,
    remaining_ms: u32,
}

#[derive(Clone, Debug)]
struct SimStageSession {
    title: String,
    scenario: String,
    max_duration_seconds: f64,
    sim_tick: u64,
    /// Independent simulated stage world isolated from live-app mutations (N5).
    stage_sim: Box<SimSpacewars>,
    history: Vec<(u64, u64, String)>,
    bookmarks: BTreeMap<String, (u64, usize)>,
}

#[derive(Clone, Debug)]
struct SimSpacewars {
    screen: String,
    scenario: String,
    ui_revision: u64,
    scenario_revision: u64,
    sim_tick: u64,
    clock_lifecycle: String,
    clock_event: Option<String>,
    clock_phase: Option<String>,
    clock_event_id: u64,
    clock_message: String,
    presents_state: String,
    frame_id: u64,
    next_lease_id: u64,
    leases: BTreeMap<String, SimLease>,
    speech: BTreeMap<String, (String, u64)>,
    duck_present: bool,
    crow_count: usize,
    brains: BTreeMap<String, (String, Option<String>)>,
    ship_on_foot: bool,
    slots: u64,
    slice_seconds: u64,
    schedule_mode: String,
    pause_after: bool,
    next_job_id: u64,
    jobs: Vec<SimJob>,
    stage_session: Option<SimStageSession>,
}

impl Default for SimSpacewars {
    fn default() -> Self {
        Self {
            screen: "gameplay".into(),
            scenario: "clock".into(),
            ui_revision: 12,
            scenario_revision: 4,
            sim_tick: 240,
            clock_lifecycle: "idle".into(),
            clock_event: None,
            clock_phase: None,
            clock_event_id: 7,
            clock_message: "SPACE WARS".into(),
            presents_state: "none".into(),
            frame_id: 0,
            next_lease_id: 0,
            leases: BTreeMap::new(),
            speech: BTreeMap::new(),
            duck_present: false,
            crow_count: 0,
            brains: BTreeMap::new(),
            ship_on_foot: false,
            slots: 4,
            slice_seconds: 900,
            schedule_mode: "priority".into(),
            pause_after: false,
            next_job_id: 21,
            stage_session: None,
            jobs: vec![
                SimJob {
                    id: 14,
                    name: "smb-v1".into(),
                    recipe: "nes-smb".into(),
                    status: "running".into(),
                    generations_done: 115,
                    generations_target: 8000,
                },
                SimJob {
                    id: 18,
                    name: "contra-v1".into(),
                    recipe: "nes-contra".into(),
                    status: "queued".into(),
                    generations_done: 0,
                    generations_target: 8000,
                },
                SimJob {
                    id: 19,
                    name: "smb2-v1".into(),
                    recipe: "nes-smb2".into(),
                    status: "queued".into(),
                    generations_done: 0,
                    generations_target: 8000,
                },
                SimJob {
                    id: 20,
                    name: "ship-v2".into(),
                    recipe: "ship-spacewars".into(),
                    status: "queued".into(),
                    generations_done: 0,
                    generations_target: 6000,
                },
            ],
        }
    }
}

impl SimSpacewars {
    fn ui_state_json(&self) -> Value {
        let controls = if self.screen == "pause.main" {
            json!([
                {"id": "pause.resume", "label": "Resume"},
                {"id": "pause.events", "label": "Clock Events"},
                {"id": "pause.exit", "label": "Exit to Launcher"}
            ])
        } else if self.screen == "launcher.main" {
            json!([
                {"id": "launcher.play", "label": "Play"},
                {"id": "launcher.training", "label": "Training"},
                {"id": "launcher.settings", "label": "Settings"}
            ])
        } else {
            json!([])
        };
        json!({
            "ok": true,
            "source": "simulated",
            "screen": self.screen,
            "scenario": self.scenario,
            "revision": self.ui_revision,
            "accepted_actions": ["up", "down", "left", "right", "confirm", "back", "start"],
            "controls": controls,
        })
    }

    fn clock_state_json(&self) -> Value {
        json!({
            "ok": true,
            "source": "simulated",
            "scenario": self.scenario,
            "scenario_revision": self.scenario_revision,
            "time": "12:34",
            "lifecycle": self.clock_lifecycle,
            "event": self.clock_event,
            "phase": self.clock_phase,
            "event_id": self.clock_event_id,
            "marquee_message": self.clock_message,
            "presents_state": self.presents_state,
        })
    }

    fn lease_json(&self, actor: &str) -> Value {
        self.leases
            .get(actor)
            .map(|l| {
                json!({
                    "lease_id": l.lease_id,
                    "directive": l.directive,
                    "target": l.target,
                    "status": l.status,
                    "remaining_ms": l.remaining_ms,
                })
            })
            .unwrap_or(Value::Null)
    }

    fn brain_for(
        &self,
        actor: &str,
        default_ctrl: &str,
        default_brain: Option<&str>,
    ) -> (String, Option<String>) {
        self.brains
            .get(actor)
            .cloned()
            .unwrap_or_else(|| (default_ctrl.to_owned(), default_brain.map(str::to_owned)))
    }

    fn active_speech(&self, actor: &str) -> Option<&str> {
        self.speech
            .get(actor)
            .filter(|(_, expires)| self.sim_tick < *expires)
            .map(|(text, _)| text.as_str())
    }

    fn prune_expired_speech(&mut self) {
        let now = self.sim_tick;
        self.speech.retain(|_, (_, expires)| now < *expires);
    }

    fn has_actor(&self, actor: &str) -> bool {
        self.scene_state_json()["actors"]
            .as_array()
            .is_some_and(|list| list.iter().any(|entry| entry["id"].as_str() == Some(actor)))
    }

    fn scene_state_json(&self) -> Value {
        let mut actors = Vec::new();
        let mut clock = Value::Null;
        let mut spacewars = Value::Null;

        if self.scenario.starts_with("clock") {
            let mut active_visitors = Vec::new();
            let duck_active = self.duck_present || self.clock_event.as_deref() == Some("duck");
            if duck_active {
                active_visitors.push("duck");
                let (ctrl, brain) = self.brain_for("clock.duck", "scripted", Some("scripted"));
                actors.push(json!({
                    "id": "clock.duck",
                    "kind": "duck",
                    "pos": [4.0, -33.0],
                    "vel": [0.0, 0.0],
                    "posture": "grounded",
                    "energy": 0.92,
                    "controller": ctrl,
                    "brain": brain,
                    "saying": self.active_speech("clock.duck"),
                    "lease": self.lease_json("clock.duck"),
                }));
            }
            let effective_crows = if self.crow_count > 0 {
                self.crow_count
            } else if self.clock_event.as_deref() == Some("crow") {
                1
            } else {
                0
            };
            if effective_crows > 0 {
                active_visitors.push("crow");
                for member in 0..effective_crows {
                    let id = format!("clock.crow:{member}");
                    let (ctrl, brain) = self.brain_for(&id, "scripted", Some("scripted"));
                    let lease = self
                        .leases
                        .get(&id)
                        .or_else(|| self.leases.get("clock.crow"))
                        .map(|l| {
                            json!({
                                "lease_id": l.lease_id,
                                "directive": l.directive,
                                "target": l.target,
                                "status": l.status,
                                "remaining_ms": l.remaining_ms,
                            })
                        })
                        .unwrap_or(Value::Null);
                    actors.push(json!({
                        "id": id,
                        "kind": "crow",
                        "pos": [-12.0 + (member as f32) * 8.0, 14.0],
                        "vel": [1.5, 0.0],
                        "posture": "perched",
                        "energy": 0.88,
                        "controller": ctrl,
                        "brain": brain,
                        "saying": self.active_speech(&id),
                        "lease": lease,
                    }));
                }
            }
            if self.clock_event.as_deref() == Some("tanks") {
                active_visitors.push("tanks");
                for (slot, x) in [(0usize, -28.0f32), (1usize, 28.0f32)] {
                    let id = format!("clock.tank:{slot}");
                    let (ctrl, brain) = self.brain_for(&id, "scripted", Some("scripted"));
                    actors.push(json!({
                        "id": id,
                        "kind": "tank",
                        "seat": slot,
                        "pos": [x, -30.0],
                        "vel": [0.0, 0.0],
                        "posture": "grounded",
                        "health": 1.0,
                        "controller": ctrl,
                        "brain": brain,
                        "saying": self.active_speech(&id),
                        "lease": self.lease_json(&id),
                    }));
                }
            }
            for (id, x) in [("clock.lamp:left", -60.0f32), ("clock.lamp:right", 60.0f32)] {
                actors.push(json!({
                    "id": id,
                    "kind": "lamp",
                    "pos": [x, 30.0],
                    "vel": [0.0, 0.0],
                    "posture": "mounted",
                    "controller": "scripted",
                    "brain": "lamp-brain",
                    "saying": self.active_speech(id),
                    "lease": self.lease_json(id),
                }));
            }
            clock = json!({
                "time_label": "12:34:56",
                "theme": "normal",
                "lifecycle": self.clock_lifecycle,
                "event_kind": self.clock_event,
                "phase": self.clock_phase,
                "arena_bounds": [-68.0, -34.0, 68.0, 34.0],
                "digits": [
                    {"slot": 0, "bounds": [-42.0, -10.0, -24.0, 18.0]},
                    {"slot": 1, "bounds": [-20.0, -10.0, -2.0, 18.0]},
                    {"slot": 2, "bounds": [6.0, -10.0, 24.0, 18.0]},
                    {"slot": 3, "bounds": [28.0, -10.0, 46.0, 18.0]},
                ],
                "active_visitors": active_visitors,
                "configured_brains": {
                    "duck": self.brains.get("clock.duck").and_then(|(_, b)| b.as_deref()).unwrap_or("scripted"),
                    "crow": self.brains.get("clock.crow").and_then(|(_, b)| b.as_deref()).unwrap_or("scripted"),
                    "tank": self.brains.get("clock.tank:0").and_then(|(_, b)| b.as_deref()).unwrap_or("scripted"),
                },
            });
        } else if self.scenario.starts_with("spacewars") {
            let (s0_ctrl, s0_brain) = self.brain_for("spacewars.ship:0", "human", None);
            let (p0_ctrl, p0_brain) = self.brain_for("spacewars.pilot:0", "human", None);
            let (s1_ctrl, s1_brain) =
                self.brain_for("spacewars.ship:1", "scripted", Some("MissionBot"));
            actors.push(json!({
                "id": "spacewars.ship:0",
                "kind": "ship",
                "seat": 0,
                "pos": [0.0, 64.0],
                "vel": [0.0, 0.0],
                "posture": if self.ship_on_foot { "unmanned_landed" } else { "landed" },
                "health": 1.0,
                "controller": s0_ctrl,
                "brain": s0_brain,
                "lease": self.lease_json("spacewars.ship:0"),
            }));
            actors.push(json!({
                "id": "spacewars.pilot:0",
                "kind": "spaceling",
                "seat": 0,
                "pos": [0.0, 64.0],
                "vel": [0.0, 0.0],
                "posture": if self.ship_on_foot { "grounded" } else { "aboard" },
                "health": 1.0,
                "controller": p0_ctrl,
                "brain": p0_brain,
                "lease": self.lease_json("spacewars.pilot:0"),
            }));
            actors.push(json!({
                "id": "spacewars.ship:1",
                "kind": "ship",
                "seat": 1,
                "pos": [220.0, 120.0],
                "vel": [-4.0, 0.0],
                "posture": "flying",
                "health": 1.0,
                "controller": s1_ctrl,
                "brain": s1_brain,
                "lease": self.lease_json("spacewars.ship:1"),
            }));
            spacewars = json!({
                "planets": [
                    {"id": 0, "pos": [0.0, 0.0], "vel": [0.0, 0.0], "radius": 60.0, "owner": 0},
                    {"id": 1, "pos": [300.0, 0.0], "vel": [0.0, 0.0], "radius": 60.0, "owner": Value::Null},
                ],
                "scores": [
                    {"seat": 0, "side": 0, "owned_planets": 1, "alive": true},
                    {"seat": 1, "side": 1, "owned_planets": 0, "alive": true},
                ],
                "match_over": false,
            });
        } else if self.scenario.starts_with("spaceling-lab") {
            let (ctrl, brain) = self.brain_for("spaceling_lab.spaceling", "human", None);
            actors.push(json!({
                "id": "spaceling_lab.spaceling",
                "kind": "spaceling",
                "seat": 0,
                "pos": [0.0, 1.0],
                "vel": [0.0, 0.0],
                "posture": "grounded",
                "controller": ctrl,
                "brain": brain,
                "lease": self.lease_json("spaceling_lab.spaceling"),
            }));
        }

        let mut state = json!({
            "schema_version": 1,
            "scenario": self.scenario,
            "scenario_revision": self.scenario_revision,
            "tick": self.sim_tick,
            "paused": self.screen == "pause.main",
            "game_over": false,
            "actors": actors,
        });
        if !clock.is_null() {
            state["clock"] = clock;
        }
        if !spacewars.is_null() {
            state["spacewars"] = spacewars;
        }
        state
    }

    fn queue_list_json(&self) -> Value {
        let items: Vec<Value> = self
            .jobs
            .iter()
            .map(|j| {
                json!({
                    "id": j.id,
                    "label": j.name,
                    "task": j.recipe,
                    "status": j.status,
                    "generations_done": j.generations_done,
                    "generations_target": j.generations_target,
                })
            })
            .collect();
        json!({
            "version": 1,
            "source": "simulated",
            "remote": "sim://framework:7878",
            "active_slots": self.slots,
            "slice_seconds": self.slice_seconds,
            "schedule_mode": self.schedule_mode,
            "pause_after_current": self.pause_after,
            "items": items,
        })
    }

    fn render_screenshot_png(&mut self) -> Result<(Vec<u8>, u32, u32)> {
        self.frame_id += 1;
        let w = 320u32;
        let h = 180u32;
        let mut img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 14, 24, 255]));
        // Draw a simple deterministic Space Wars Clock frame that reflects the
        // current screen and active Clock event so VLM / test checks observe changes.
        let accent = match self.clock_event.as_deref() {
            Some("duck") => image::Rgba([250, 204, 21, 255]),
            Some("crow") => image::Rgba([192, 132, 252, 255]),
            Some("tanks") => image::Rgba([248, 113, 113, 255]),
            Some("snow") | Some("rain") => image::Rgba([56, 189, 248, 255]),
            Some(_) => image::Rgba([52, 211, 153, 255]),
            None if self.screen == "pause.main" => image::Rgba([251, 146, 60, 255]),
            None => image::Rgba([96, 165, 250, 255]),
        };
        // Border frame
        for x in 12..(w - 12) {
            img.put_pixel(x, 12, accent);
            img.put_pixel(x, h - 13, accent);
        }
        for y in 12..(h - 12) {
            img.put_pixel(12, y, accent);
            img.put_pixel(w - 13, y, accent);
        }
        // Four stylized Clock digit blocks in center
        for slot in 0..4u32 {
            let x0 = 48 + slot * 58 + if slot >= 2 { 16 } else { 0 };
            for y in 54..124 {
                for x in x0..(x0 + 36) {
                    let edge = x == x0 || x == x0 + 35 || y == 54 || y == 123 || y == 88;
                    if edge {
                        img.put_pixel(x, y, accent);
                    }
                }
            }
        }
        // Colon + event activity indicator dot encoding frame_id
        for dy in 0..6u32 {
            for dx in 0..6u32 {
                img.put_pixel(158 + dx, 74 + dy, accent);
                img.put_pixel(158 + dx, 100 + dy, accent);
                if self.clock_event.is_some() {
                    let bar_x = 24 + ((self.frame_id as u32 * 13 + dx) % (w - 48));
                    img.put_pixel(bar_x, 146 + dy, accent);
                }
            }
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| format!("failed to encode simulated screenshot PNG: {e}"))?;
        Ok((png, w, h))
    }
}

pub struct SpacewarsWorkspace {
    target: SpacewarsTarget,
    allow_app_control: bool,
    allow_training_mutations: bool,
    notes_path: PathBuf,
    stage_supervisor_bin: Option<PathBuf>,
    sim: Option<SimSpacewars>,
    stage_session: Option<StageSessionProcess>,
    in_flight_oneshot: Option<StageSessionProcess>,
    pending_stage_cleanups: Vec<PendingStageCleanup>,
}

impl SpacewarsWorkspace {
    pub fn open(
        target: SpacewarsTarget,
        allow_app_control: bool,
        allow_training_mutations: bool,
        notes_path: PathBuf,
    ) -> Result<Self> {
        let sim = matches!(target, SpacewarsTarget::Simulated).then(SimSpacewars::default);
        Ok(Self {
            target,
            allow_app_control,
            allow_training_mutations,
            notes_path,
            stage_supervisor_bin: None,
            sim,
            stage_session: None,
            in_flight_oneshot: None,
            pending_stage_cleanups: Vec::new(),
        })
    }

    pub fn with_stage_supervisor_bin(mut self, path: PathBuf) -> Self {
        self.stage_supervisor_bin = Some(path);
        self
    }

    pub fn has_active_stage_session(&self) -> bool {
        self.stage_session.is_some() || self.sim.as_ref().is_some_and(|s| s.stage_session.is_some())
    }

    pub fn binding(&self) -> Value {
        // Deliberately omit `allow_app_control` and `allow_training_mutations`
        // so operators can toggle either gate mid-session without breaking
        // session resumption or conversation history.
        let target = match &self.target {
            SpacewarsTarget::Live {
                socket,
                training_remote,
                ..
            } => json!({
                "kind": "live",
                "socket": socket,
                "training_remote": training_remote,
            }),
            SpacewarsTarget::Simulated => json!({
                "kind": "simulated",
            }),
        };
        json!({
            "profile": PROFILE,
            "target": target,
            "notes_path": self.notes_path,
        })
    }

    pub fn inventory(&self) -> String {
        let desc = match &self.target {
            SpacewarsTarget::Live {
                socket,
                training_remote,
                ..
            } => {
                let remote = training_remote
                    .as_deref()
                    .unwrap_or("local/env default (SPACEWARS_TRAINING_REMOTE or 127.0.0.1:7878)");
                format!(
                    "Live Space Wars targets: app socket {} and training remote {}.",
                    socket.display(),
                    remote
                )
            }
            SpacewarsTarget::Simulated => {
                "Simulated Space Wars app and remote training cluster (--spacewars-sim).".into()
            }
        };
        format!(
            "{desc} Operator toggles app_control and training_mutations live; gated mutations return pending_confirmation for Confirm & Run. Notes: {}.",
            self.notes_path.display()
        )
    }

    pub fn target_label(&self) -> String {
        match &self.target {
            SpacewarsTarget::Live {
                socket,
                training_remote,
                ..
            } => match training_remote {
                Some(remote) => format!("live ({}, trainer {remote})", socket.display()),
                None => format!("live ({})", socket.display()),
            },
            SpacewarsTarget::Simulated => "simulated (spacewars-sim)".into(),
        }
    }

    async fn check_ready(&mut self, _deadline: Instant, _cancel: CancellationToken) -> Result<()> {
        match &self.target {
            SpacewarsTarget::Simulated => Ok(()),
            SpacewarsTarget::Live {
                spacewars_cli,
                engine_agent,
                engine_client,
                ..
            } => {
                let has_cli = binary_resolvable(spacewars_cli);
                let has_agent = binary_resolvable(engine_agent);
                let has_client = binary_resolvable(engine_client);
                if !has_cli && !has_agent && !has_client {
                    return Err(format!(
                        "none of spacewars-cli ({}), engine-agent ({}), or engine-client ({}) could be found; install them into ~/.local/bin or pass --spacewars-cli / --engine-agent / --engine-client",
                        spacewars_cli.display(),
                        engine_agent.display(),
                        engine_client.display()
                    )
                    .into());
                }
                Ok(())
            }
        }
    }

    fn save_tool_image(&self, sha256: &str, ext: &str, bytes: &[u8]) {
        let Some(parent) = self
            .notes_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        else {
            return;
        };
        if sha256.is_empty() || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return;
        }
        let dir = parent.join("tool-images");
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let filename = format!("{sha256}.{ext}");
        // N2: Retain the verified `O_DIRECTORY | O_NOFOLLOW` descriptor across
        // temporary file creation and atomic rename (zero directory-swap TOCTOU).
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, openat};
            let Ok(dir_fd) = openat(
                rustix::fs::CWD,
                &dir,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) else {
                return;
            };
            let dir_file = fs::File::from(dir_fd);
            let _ = write_atomic_in_dir(&dir_file, &filename, bytes);
        }
        #[cfg(not(unix))]
        {
            let _ = write_atomic(&dir.join(&filename), bytes);
        }
    }

    pub async fn execute_tool(
        &mut self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Outcome {
        if cancel.is_cancelled() || deadline <= Instant::now() {
            return Outcome::Tool(json!({
                "ok": false,
                "error": "spacewars tool cancelled or deadline expired",
            }));
        }
        let res = match request.name.as_str() {
            // Read-only app tools
            "spacewars_status" => self.tool_status(deadline, cancel).await.map(Outcome::Tool),
            "spacewars_screenshot" => self.tool_screenshot(deadline, cancel).await,
            "spacewars_ui_state" => self
                .tool_spacewars_readonly(&["ui", "state", "--json"], "ui_state", deadline, cancel)
                .await
                .map(Outcome::Tool),
            "spacewars_ui_wait" => self
                .tool_ui_wait(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "spacewars_host_scenarios" => self
                .tool_spacewars_readonly(
                    &["host", "scenarios", "--json"],
                    "host_scenarios",
                    deadline,
                    cancel,
                )
                .await
                .map(Outcome::Tool),
            "spacewars_clock_state" => self
                .tool_spacewars_readonly(
                    &["clock", "state", "--json"],
                    "clock_state",
                    deadline,
                    cancel,
                )
                .await
                .map(Outcome::Tool),
            "spacewars_clock_events" => self
                .tool_spacewars_readonly(
                    &["clock", "events", "--json"],
                    "clock_events",
                    deadline,
                    cancel,
                )
                .await
                .map(Outcome::Tool),
            "spacewars_clock_wait" => self
                .tool_clock_wait(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "spacewars_scene_state" => self
                .tool_spacewars_readonly(
                    &["scene", "state", "--json"],
                    "scene_state",
                    deadline,
                    cancel,
                )
                .await
                .map(Outcome::Tool),
            "spacewars_scene_wait" => self
                .tool_scene_wait(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "spacewars_film_play" => self
                .tool_film_play(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "spacewars_stage_session" => {
                self.tool_stage_session(&request.arguments, deadline, cancel)
                    .await
            }

            // Mutating app tools (governed by allow_app_control)
            "spacewars_ui_activate"
            | "spacewars_ui_press"
            | "spacewars_host_training"
            | "spacewars_host_launch"
            | "spacewars_clock_trigger"
            | "spacewars_clock_message"
            | "spacewars_clock_presents"
            | "spacewars_host_pause"
            | "spacewars_input_press"
            | "spacewars_scene_brain"
            | "spacewars_scene_direct"
            | "spacewars_scene_say"
            | "spacewars_scene_cue"
            | "spacewars_scene_clear" => self
                .tool_app_mutation(&request.name, &request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),

            // Read-only training tools
            "training_queue_list" => self
                .tool_training_queue_list(deadline, cancel)
                .await
                .map(Outcome::Tool),
            "training_runs_list" => self
                .tool_training_runs_list(deadline, cancel)
                .await
                .map(Outcome::Tool),
            "training_run_inspect" => self
                .tool_training_run_inspect(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "training_brain_list" => self
                .tool_training_brain_list(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "training_analyze" => self
                .tool_training_analyze(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),

            // Mutating training tools (governed by allow_training_mutations)
            "training_queue_enqueue"
            | "training_queue_move"
            | "training_queue_job_control"
            | "training_queue_flow"
            | "training_queue_schedule" => self
                .tool_training_mutation(&request.name, &request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),

            // Session notes
            "read_notes" => Ok(Outcome::Tool(self.tool_read_notes())),
            "update_notes" => Ok(Outcome::Tool(self.tool_update_notes(&request.arguments))),

            other => Ok(Outcome::Tool(json!({
                "ok": false,
                "error": format!("unknown spacewars tool: {other}"),
            }))),
        };
        match res {
            Ok(outcome) => outcome,
            Err(error) => Outcome::Tool(json!({
                "ok": false,
                "error": error.to_string(),
            })),
        }
    }

    async fn tool_status(&mut self, deadline: Instant, cancel: CancellationToken) -> Result<Value> {
        if let Some(sim) = &self.sim {
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "screen": sim.screen,
                "scenario": sim.scenario,
                "ui_revision": sim.ui_revision,
                "clock_lifecycle": sim.clock_lifecycle,
                "clock_event": sim.clock_event,
                "authority": {
                    "allow_app_control": self.allow_app_control,
                    "allow_training_mutations": self.allow_training_mutations,
                },
            }));
        }
        let SpacewarsTarget::Live {
            socket,
            training_remote,
            spacewars_cli,
            film_dir,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let socket_str = socket.to_string_lossy().into_owned();
        let training_remote = training_remote.clone();
        let film_dir_str = film_dir.as_ref().map(|p| p.to_string_lossy().into_owned());
        let program = spacewars_cli.clone();
        let args = vec![
            "--socket".to_owned(),
            socket.display().to_string(),
            "status".to_owned(),
        ];
        let mut out = self
            .run_cli_command(&program, &args, deadline, cancel)
            .await;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("socket".into(), json!(socket_str));
            obj.insert("training_remote".into(), json!(training_remote));
            obj.insert("film_dir".into(), json!(film_dir_str));
            obj.insert(
                "authority".into(),
                json!({
                    "allow_app_control": self.allow_app_control,
                    "allow_training_mutations": self.allow_training_mutations,
                }),
            );
        }
        Ok(out)
    }

    async fn tool_film_play(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let get_schema = args
            .get("get_schema")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let validate_only = args
            .get("validate_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let no_narration = args
            .get("no_narration")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fps = args.get("fps").and_then(Value::as_u64);

        if self.sim.is_some() {
            if get_schema {
                return Ok(json!({
                    "ok": true,
                    "source": "simulated",
                    "authoritative": false,
                    "note": "Simulated summary only; run live against `engine-client --film-schema` for the authoritative schema and example.",
                    "data": {
                        "schema_version": 1,
                        "supported_scenarios": ["clock", "spacewars", "spacewars-classic", "spaceling-lab", "pizza"],
                        "beats": ["caption", "trigger", "direct", "say", "clear", "brain", "wait", "hold", "parallel"],
                    }
                }));
            }
            let title = args["script"]["title"]
                .as_str()
                .unwrap_or("Stage Play")
                .to_owned();
            let scenario = args["script"]["scenario"]
                .as_str()
                .unwrap_or("clock")
                .to_owned();
            let beats = args["script"]["beats"].as_array().map_or(0, Vec::len);
            let effective_fps = fps.or_else(|| args["script"]["fps"].as_u64()).unwrap_or(30);
            let effective_narrated = !no_narration
                && args["script"]["narration"]["enabled"]
                    .as_bool()
                    .unwrap_or(true);
            if validate_only {
                return Ok(json!({
                    "ok": true,
                    "source": "simulated",
                    "validated_only": true,
                    "authoritative": false,
                    "note": "Simulated acknowledgement only (not validated by engine-client); run live against `engine-client --film-validate` for authoritative schema checking.",
                    "title": title,
                    "scenario": scenario,
                    "total_beats": beats,
                }));
            }
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "authoritative": false,
                "note": "Simulated acknowledgement only (no MP4 file rendered or validated); run live against `engine-client --film` to render video.",
                "data": {
                    "schema_version": 1,
                    "ok": true,
                    "title": title,
                    "scenario": scenario,
                    "fps": effective_fps,
                    "narrated": effective_narrated,
                    "beats_completed": beats,
                    "total_beats": beats,
                    "output_path": Value::Null,
                }
            }));
        }

        let SpacewarsTarget::Live {
            engine_client,
            film_dir,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let engine_client = engine_client.clone();
        let film_dir = film_dir.clone();

        if get_schema {
            let cli_args = vec![OsString::from("--film-schema")];
            return Ok(self
                .run_cli_command_os(&engine_client, &cli_args, deadline, cancel)
                .await);
        }

        let Some(script) = args.get("script") else {
            return Ok(json!({
                "ok": false,
                "error": "spacewars_film_play requires `script` unless get_schema=true",
            }));
        };

        if !validate_only && film_dir.is_none() {
            return Ok(json!({
                "ok": false,
                "error": "film_dir is not configured; pass --spacewars-film-dir <DIR> or set SPACEWARS_FILM_DIR (outside any Git repository)",
            }));
        }

        let script_bytes = serde_json::to_vec_pretty(script)
            .map_err(|e| format!("failed serializing stage-play script: {e}"))?;
        let token = playtime_local::Token::generate()
            .map_err(|e| format!("failed generating temp script token: {e}"))?;
        let tmp_path =
            std::env::temp_dir().join(format!("playtime-stage-play-{}.json", token.expose()));
        let mut guard = write_private_temp_script(&tmp_path, &script_bytes)?;

        let cli_args: Vec<OsString> = if validate_only {
            vec![
                OsString::from("--film-validate"),
                tmp_path.as_os_str().to_owned(),
            ]
        } else {
            let mut argv = vec![
                OsString::from("--film"),
                tmp_path.as_os_str().to_owned(),
                OsString::from("--film-dir"),
                film_dir.as_ref().unwrap().as_os_str().to_owned(),
                OsString::from("--film-json"),
            ];
            if let Some(fps) = fps {
                argv.push(OsString::from("--film-fps"));
                argv.push(OsString::from(fps.to_string()));
            }
            if no_narration {
                argv.push(OsString::from("--film-no-narration"));
            }
            argv
        };

        let mut out = self
            .run_cli_command_os(&engine_client, &cli_args, deadline, cancel)
            .await;
        if let Err(cleanup_err) = guard.cleanup_now()
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("temp_cleanup_error".into(), json!(cleanup_err));
        }
        Ok(out)
    }

    /// Transfers ownership of `proc` into `self.pending_stage_cleanups` BEFORE
    /// awaiting supervisor confirmation, so cancelling or dropping the future
    /// never loses cleanup ownership. Returns `true` if confirmation is still
    /// pending when `deadline` expires.
    async fn begin_stage_teardown(
        &mut self,
        proc: StageSessionProcess,
        graceful: bool,
        deadline: Instant,
    ) -> bool {
        let pending = proc.into_pending_cleanup(graceful);
        self.pending_stage_cleanups.push(pending);
        self.drain_pending_stage_cleanups(deadline).await;
        !self.pending_stage_cleanups.is_empty()
    }

    async fn drain_pending_stage_cleanups(&mut self, deadline: Instant) {
        // Borrow each cleanup entry in place inside `self.pending_stage_cleanups`
        // so dropping the future mid-await leaves every unsettled supervisor
        // handle retained on the workspace.
        for item in &mut self.pending_stage_cleanups {
            let _ = item.await_cleaned(deadline).await;
        }
        self.pending_stage_cleanups
            .retain(|item| !item.is_settled());
    }

    /// Unified pending-cleanup fence (N6): drains any abandoned in-flight
    /// supervised oneshot AND any previously unsettled supervisor cleanups.
    /// Returns `Some(error_json)` if any supervisor cleanup remains unresolved.
    async fn drain_and_gate_pending_stage_cleanups(
        &mut self,
        wait_budget: Duration,
        op: Option<&str>,
    ) -> Option<Value> {
        if let Some(stale) = self.in_flight_oneshot.take() {
            self.pending_stage_cleanups
                .push(stale.into_pending_cleanup(false));
        }
        if !self.pending_stage_cleanups.is_empty() {
            self.drain_pending_stage_cleanups(Instant::now() + wait_budget)
                .await;
            if !self.pending_stage_cleanups.is_empty() {
                let mut out = json!({
                    "ok": false,
                    "cleanup_uncertain": true,
                    "error": "previous Space Wars supervisor cleanup is still unresolved; cannot launch another process until cleanup completes",
                });
                if let Some(op_name) = op {
                    out["op"] = json!(op_name);
                }
                return Some(out);
            }
        }
        None
    }

    /// Executes a one-shot subprocess through `playtime-stage-supervisor` with
    /// workspace-owned `in_flight_oneshot` / `pending_stage_cleanups` tracking,
    /// kernel-verified `pidfd` ownership, and `ECHILD` descendant cleanup
    /// confirmation (B1.4a / B1.5b / B1.6 / N6).
    async fn run_supervised_oneshot_raw(
        &mut self,
        program: &Path,
        program_args: &[OsString],
        deadline: Instant,
        cancel: CancellationToken,
        detect_overflow: bool,
    ) -> std::result::Result<
        (
            std::result::Result<(), &'static str>,
            Vec<u8>,
            String,
            Option<i32>,
            bool,
        ),
        Value,
    > {
        let teardown_deadline = || Instant::now() + Duration::from_secs(3);

        // N6: Gate on ALL pending supervisor cleanups (not just `in_flight_oneshot`).
        if let Some(blocked) = self
            .drain_and_gate_pending_stage_cleanups(Duration::from_millis(500), None)
            .await
        {
            return Err(blocked);
        }

        let (proc, listener) = match StageSessionProcess::launch_sync_args(
            program,
            program_args,
            self.stage_supervisor_bin.as_deref(),
        ) {
            Ok(pair) => pair,
            Err((error, maybe_cleanup)) => {
                let mut cleanup_uncertain = false;
                if let Some(pending) = maybe_cleanup {
                    self.pending_stage_cleanups.push(*pending);
                    self.drain_pending_stage_cleanups(teardown_deadline()).await;
                    cleanup_uncertain = !self.pending_stage_cleanups.is_empty();
                }
                let mut out = json!({
                    "ok": false,
                    "error": error,
                });
                if cleanup_uncertain {
                    out["cleanup_uncertain"] = json!(true);
                }
                return Err(out);
            }
        };

        // B1.5b: Store on the workspace BEFORE the first `.await` so dropping
        // or aborting this future never loses cleanup ownership.
        self.in_flight_oneshot = Some(proc);

        if let Err(err) = self
            .in_flight_oneshot
            .as_mut()
            .unwrap()
            .complete_handshake(listener, deadline, cancel.clone())
            .await
        {
            let timed_out = Instant::now() >= deadline && !cancel.is_cancelled();
            let proc = self.in_flight_oneshot.take().unwrap();
            let stderr = proc.stderr_tail();
            let cleanup_uncertain = self
                .begin_stage_teardown(proc, false, teardown_deadline())
                .await;
            let mut out = json!({
                "ok": false,
                "timed_out": timed_out,
                "error": err,
            });
            if cleanup_uncertain {
                out["cleanup_uncertain"] = json!(true);
            }
            if !stderr.is_empty() {
                out["stderr"] = json!(stderr);
            }
            return Err(out);
        }

        // One-shot commands read no stdin; close stdin immediately.
        self.in_flight_oneshot.as_mut().unwrap().stdin.take();

        // B1: Track process completion via supervisor `Cleaned` events independently
        // of stdout EOF or capture caps! Closing stdout early or exceeding the
        // capture cap MUST NOT kill a still-running command before `deadline`.
        let mut stdout_bytes = Vec::new();
        let mut stdout_eof = false;
        let mut overflowed = false;
        let mut supervisor_done = false;
        let mut scratch = [0u8; 4096];
        let read_res: std::result::Result<(), &'static str> = loop {
            if supervisor_done {
                break Ok(());
            }
            let proc = self.in_flight_oneshot.as_mut().unwrap();
            let control_reader = &mut proc.control_reader;
            let stdout_inner = &mut proc.stdout.inner;
            enum OneShotPoll {
                Event(SupervisorEvent),
                Stdout(std::io::Result<usize>),
            }
            let poll_out = tokio::select! {
                biased;
                _ = cancel.cancelled() => break Err("cancelled"),
                _ = tokio::time::sleep_until(deadline) => break Err("timed_out"),
                ev = async {
                    match control_reader.as_mut() {
                        Some(reader) => read_supervisor_event(reader).await,
                        None => SupervisorEvent::Disconnected,
                    }
                } => OneShotPoll::Event(ev),
                res = stdout_inner.read(&mut scratch), if !stdout_eof => OneShotPoll::Stdout(res),
            };
            match poll_out {
                OneShotPoll::Event(ev) => match ev {
                    SupervisorEvent::Cleaned {
                        confirmed,
                        exit_code,
                        ..
                    } => {
                        proc.supervisor_cleaned = Some(confirmed);
                        if exit_code.is_some() {
                            proc.leader_exit_code = exit_code;
                        }
                        supervisor_done = true;
                    }
                    SupervisorEvent::Ready => {
                        proc.saw_ready = true;
                    }
                    SupervisorEvent::SpawnError(_)
                    | SupervisorEvent::Disconnected
                    | SupervisorEvent::Malformed(_) => {
                        supervisor_done = true;
                    }
                },
                OneShotPoll::Stdout(res) => match res {
                    Ok(0) => {
                        stdout_eof = true;
                    }
                    Ok(n) => {
                        if detect_overflow {
                            let want = (MAX_STDOUT_BYTES + 1).saturating_sub(stdout_bytes.len());
                            stdout_bytes.extend_from_slice(&scratch[..n.min(want)]);
                            if stdout_bytes.len() > MAX_STDOUT_BYTES {
                                overflowed = true;
                                break Ok(());
                            }
                        } else if stdout_bytes.len() < MAX_STDOUT_BYTES {
                            let want = MAX_STDOUT_BYTES - stdout_bytes.len();
                            stdout_bytes.extend_from_slice(&scratch[..n.min(want)]);
                        }
                    }
                    Err(_) => break Err("io_error"),
                },
            }
        };

        // If supervisor reported completion before all buffered stdout pipe bytes
        // were read, perform a bounded final stdout drain so nothing is truncated.
        if read_res.is_ok() && !overflowed && !stdout_eof {
            let drain_deadline = Instant::now() + Duration::from_millis(150);
            loop {
                let rem = drain_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let proc = self.in_flight_oneshot.as_mut().unwrap();
                match tokio::time::timeout(rem, proc.stdout.inner.read(&mut scratch)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(n)) => {
                        if detect_overflow {
                            let want = (MAX_STDOUT_BYTES + 1).saturating_sub(stdout_bytes.len());
                            stdout_bytes.extend_from_slice(&scratch[..n.min(want)]);
                            if stdout_bytes.len() > MAX_STDOUT_BYTES {
                                overflowed = true;
                                break;
                            }
                        } else if stdout_bytes.len() < MAX_STDOUT_BYTES {
                            let want = MAX_STDOUT_BYTES - stdout_bytes.len();
                            stdout_bytes.extend_from_slice(&scratch[..n.min(want)]);
                        }
                    }
                }
            }
        }

        let proc = self.in_flight_oneshot.take().unwrap();
        let stderr_buf_arc = Arc::clone(&proc.stderr_buf);

        // Transfer into `self.pending_stage_cleanups` BEFORE awaiting cleanup
        // confirmation so dropping the future mid-cleanup retains the handle!
        let idx = self.pending_stage_cleanups.len();
        self.pending_stage_cleanups
            .push(proc.into_pending_cleanup(read_res.is_ok() && !overflowed));
        let settled = self.pending_stage_cleanups[idx]
            .await_cleaned(teardown_deadline())
            .await;
        let child_exit_code = self.pending_stage_cleanups[idx].leader_exit_code;
        self.pending_stage_cleanups
            .retain(|item| !item.is_settled());

        // Read stderr AFTER `await_cleaned()` finishes its bounded stderr-task drain
        // so late diagnostics written after stdout closed are never lost (B1).
        let stderr_tail = {
            let guard = stderr_buf_arc.lock().unwrap_or_else(|e| e.into_inner());
            String::from_utf8_lossy(&guard).trim().to_owned()
        };

        Ok((
            read_res,
            stdout_bytes,
            stderr_tail,
            child_exit_code,
            settled,
        ))
    }

    /// Runs a one-shot stage schema helper (`engine-client --stage-session-schema`)
    /// through the dedicated `playtime-stage-supervisor` with strict UTF-8,
    /// overflow detection, and JSON-object validation (B1.5b/B1.6/N3/N6).
    async fn run_supervised_oneshot(
        &mut self,
        program: &Path,
        program_args: &[OsString],
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Value {
        let (read_res, stdout_bytes, stderr_tail, child_exit_code, settled) = match self
            .run_supervised_oneshot_raw(program, program_args, deadline, cancel, true)
            .await
        {
            Ok(tuple) => tuple,
            Err(err_json) => return err_json,
        };
        let overflowed = read_res.is_ok() && stdout_bytes.len() > MAX_STDOUT_BYTES;

        match read_res {
            Err("cancelled") => {
                let mut out = json!({
                    "ok": false,
                    "timed_out": false,
                    "error": "stage schema query cancelled",
                });
                if !settled {
                    out["cleanup_uncertain"] = json!(true);
                }
                if !stderr_tail.is_empty() {
                    out["stderr"] = json!(stderr_tail);
                }
                out
            }
            Err("timed_out") => {
                let mut out = json!({
                    "ok": false,
                    "timed_out": true,
                    "error": format!("{} timed out", program.display()),
                });
                if !settled {
                    out["cleanup_uncertain"] = json!(true);
                }
                if !stderr_tail.is_empty() {
                    out["stderr"] = json!(stderr_tail);
                }
                out
            }
            Err(_) => {
                let mut out = json!({
                    "ok": false,
                    "error": format!("failed reading stdout from {}", program.display()),
                });
                if !settled {
                    out["cleanup_uncertain"] = json!(true);
                }
                if !stderr_tail.is_empty() {
                    out["stderr"] = json!(stderr_tail);
                }
                out
            }
            Ok(()) if overflowed => {
                let mut out = json!({
                    "ok": false,
                    "error": format!(
                        "{} schema output exceeded {} byte limit",
                        program.display(),
                        MAX_STDOUT_BYTES
                    ),
                });
                if !settled {
                    out["cleanup_uncertain"] = json!(true);
                }
                if !stderr_tail.is_empty() {
                    out["stderr"] = json!(stderr_tail);
                }
                out
            }
            Ok(()) => {
                let ok_exit = child_exit_code == Some(0);
                if ok_exit {
                    let stdout_str = match String::from_utf8(stdout_bytes) {
                        Ok(s) => s,
                        Err(e) => {
                            let mut out = json!({
                                "ok": false,
                                "exit_code": 0,
                                "error": format!(
                                    "{} emitted non-UTF-8 schema output: {e}",
                                    program.display()
                                ),
                            });
                            if !settled {
                                out["cleanup_uncertain"] = json!(true);
                            }
                            return out;
                        }
                    };
                    match serde_json::from_str::<Value>(stdout_str.trim()) {
                        Ok(parsed) if parsed.is_object() => {
                            let mut out = json!({
                                "ok": true,
                                "exit_code": 0,
                                "data": parsed,
                            });
                            if !settled {
                                out["cleanup_uncertain"] = json!(true);
                            }
                            out
                        }
                        Ok(_) => {
                            let mut out = json!({
                                "ok": false,
                                "exit_code": 0,
                                "error": format!("{} schema output must be a JSON object", program.display()),
                            });
                            if !settled {
                                out["cleanup_uncertain"] = json!(true);
                            }
                            out
                        }
                        Err(e) => {
                            let mut out = json!({
                                "ok": false,
                                "exit_code": 0,
                                "error": format!("{} emitted invalid schema JSON: {e}", program.display()),
                            });
                            if !settled {
                                out["cleanup_uncertain"] = json!(true);
                            }
                            out
                        }
                    }
                } else {
                    let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
                    let err_msg = if !stderr_tail.is_empty() {
                        stderr_tail.clone()
                    } else if !stdout_str.is_empty() {
                        stdout_str
                    } else {
                        format!(
                            "{} exited with status {:?}",
                            program.display(),
                            child_exit_code
                        )
                    };
                    let mut out = json!({
                        "ok": false,
                        "exit_code": child_exit_code,
                        "error": err_msg,
                    });
                    if !settled {
                        out["cleanup_uncertain"] = json!(true);
                    }
                    out
                }
            }
        }
    }

    async fn run_cli_command(
        &mut self,
        program: &Path,
        args: &[String],
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Value {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        self.run_cli_command_os(program, &os_args, deadline, cancel)
            .await
    }

    /// Executes a generic Space Wars CLI command (`spacewars-cli`, `engine-agent`,
    /// `engine-client --film*`). On Linux, runs through the dedicated
    /// `playtime-stage-supervisor` so timeouts, cancellations, dropped futures,
    /// and grandchildren ignoring `SIGTERM` all receive identical `PR_SET_CHILD_SUBREAPER`
    /// + kernel-verified `pidfd` + `ECHILD` cleanup confirmation (B1.4a).
    async fn run_cli_command_os(
        &mut self,
        program: &Path,
        args: &[OsString],
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Value {
        #[cfg(target_os = "linux")]
        {
            let soft_deadline = deadline
                .checked_sub(Duration::from_secs(10))
                .filter(|d| *d > Instant::now() + Duration::from_secs(1))
                .unwrap_or(deadline);
            let (read_res, stdout_bytes, stderr_str, child_exit_code, settled) = match self
                .run_supervised_oneshot_raw(program, args, soft_deadline, cancel, false)
                .await
            {
                Ok(tuple) => tuple,
                Err(err_json) => return err_json,
            };
            let cleanup_uncertain = !settled;
            let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
            match read_res {
                Err("cancelled") => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("ok".into(), json!(false));
                    obj.insert("timed_out".into(), json!(false));
                    obj.insert("error".into(), json!("command cancelled"));
                    if cleanup_uncertain {
                        obj.insert("cleanup_uncertain".into(), json!(true));
                    }
                    if !stderr_str.is_empty() {
                        obj.insert("stderr".into(), json!(stderr_str));
                    }
                    Value::Object(obj)
                }
                Err("timed_out") => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("ok".into(), json!(false));
                    obj.insert("timed_out".into(), json!(true));
                    obj.insert("error".into(), json!("command timed out"));
                    if cleanup_uncertain {
                        obj.insert("cleanup_uncertain".into(), json!(true));
                    }
                    if !stderr_str.is_empty() {
                        obj.insert("stderr".into(), json!(stderr_str));
                    }
                    Value::Object(obj)
                }
                Err(_) => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("ok".into(), json!(false));
                    obj.insert("timed_out".into(), json!(false));
                    obj.insert(
                        "error".into(),
                        json!(format!("failed reading stdout from {}", program.display())),
                    );
                    if cleanup_uncertain {
                        obj.insert("cleanup_uncertain".into(), json!(true));
                    }
                    if !stderr_str.is_empty() {
                        obj.insert("stderr".into(), json!(stderr_str));
                    }
                    Value::Object(obj)
                }
                Ok(()) => format_cli_exit_response(
                    program,
                    child_exit_code,
                    stdout_str,
                    stderr_str,
                    cleanup_uncertain,
                ),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            run_cli_command_os_non_linux(program, args, deadline, cancel).await
        }
    }

    async fn tool_stage_session(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let get_schema = args
            .get("get_schema")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let no_narration = args
            .get("no_narration")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if self.sim.is_some() {
            return self.tool_stage_session_sim(args, get_schema);
        }

        let SpacewarsTarget::Live {
            engine_client,
            film_dir,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let engine_client = engine_client.clone();
        let film_dir = film_dir.clone();

        if get_schema {
            let cli_args = vec![OsString::from("--stage-session-schema")];
            let mut out = self
                .run_supervised_oneshot(&engine_client, &cli_args, deadline, cancel)
                .await;
            annotate_stage_schema_or_capability(&mut out);
            return Ok(Outcome::Tool(out));
        }

        let Some(request) = args.get("request").filter(|v| v.is_object()) else {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": "spacewars_stage_session requires `request` unless get_schema=true",
            })));
        };
        let Some(req_obj) = request.as_object() else {
            unreachable!();
        };
        let Some(op) = req_obj.get("op").and_then(Value::as_str) else {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": "spacewars_stage_session request requires string field `op`",
            })));
        };

        // Defense-in-depth host path containment, correlation ownership, and
        // empty-op strictness (mirrors validation.rs).
        if req_obj.contains_key("request_id") {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "op": op,
                "error": "spacewars_stage_session request_id is managed internally by Playtime",
            })));
        }
        if op == "start" && req_obj.contains_key("snapshot_dir") {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "op": op,
                "error": "spacewars_stage_session start does not accept host `snapshot_dir`",
            })));
        }
        if matches!(op, "close" | "state" | "snapshot") && req_obj.len() > 1 {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "op": op,
                "error": format!("spacewars_stage_session op {op:?} does not accept additional fields"),
            })));
        }
        if op == "finish" {
            for forbidden in ["output", "film_dir", "save_script", "overwrite"] {
                if req_obj.contains_key(forbidden) {
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "op": op,
                        "error": format!(
                            "spacewars_stage_session finish does not accept `{forbidden}`; output is managed inside Playtime's configured film directory"
                        ),
                    })));
                }
            }
            if film_dir.is_none() {
                return Ok(Outcome::Tool(json!({
                    "ok": false,
                    "op": op,
                    "error": "film_dir is not configured; pass --spacewars-film-dir <DIR> or set SPACEWARS_FILM_DIR (outside any Git repository)",
                })));
            }
        }

        let teardown_deadline = || Instant::now() + Duration::from_secs(3);

        match op {
            "start" => {
                if let Some(blocked) = self
                    .drain_and_gate_pending_stage_cleanups(
                        Duration::from_millis(500),
                        Some("start"),
                    )
                    .await
                {
                    return Ok(Outcome::Tool(blocked));
                }
                if let Some(existing) = self.stage_session.as_mut() {
                    if existing.is_poisoned_or_dead() {
                        let old_proc = self.stage_session.take().unwrap();
                        if self
                            .begin_stage_teardown(old_proc, false, teardown_deadline())
                            .await
                        {
                            return Ok(Outcome::Tool(json!({
                                "ok": false,
                                "op": "start",
                                "cleanup_uncertain": true,
                                "error": "previous stage session cleanup is still unresolved; cannot start a new session",
                            })));
                        }
                    } else {
                        return Ok(Outcome::Tool(json!({
                            "ok": false,
                            "op": "start",
                            "error": "a stage session is already active; call op='rewind' or op='close' before starting another",
                        })));
                    }
                }
                // B1.5: Launch supervisor synchronously via `std::process::Command`
                // and register ownership BEFORE the first `.await`, so pipe
                // registration errors, cancellation, or future drop never lose
                // cleanup ownership.
                let (proc, listener) = match StageSessionProcess::launch_sync(
                    &engine_client,
                    self.stage_supervisor_bin.as_deref(),
                    film_dir.as_deref(),
                    no_narration,
                ) {
                    Ok(pair) => pair,
                    Err((error, maybe_cleanup)) => {
                        let cleanup_uncertain = if let Some(pending) = maybe_cleanup {
                            self.pending_stage_cleanups.push(*pending);
                            self.drain_pending_stage_cleanups(teardown_deadline()).await;
                            !self.pending_stage_cleanups.is_empty()
                        } else {
                            false
                        };
                        let mut out = json!({
                            "ok": false,
                            "op": "start",
                            "error": error,
                        });
                        if cleanup_uncertain {
                            out["cleanup_uncertain"] = json!(true);
                        }
                        compact_stage_session_response(&mut out);
                        return Ok(Outcome::Tool(out));
                    }
                };
                self.stage_session = Some(proc);
                if let Err(handshake_err) = self
                    .stage_session
                    .as_mut()
                    .unwrap()
                    .complete_handshake(listener, deadline, cancel.clone())
                    .await
                {
                    let proc = self.stage_session.take().unwrap();
                    let stderr = proc.stderr_tail();
                    let cleanup_uncertain = self
                        .begin_stage_teardown(proc, false, teardown_deadline())
                        .await;
                    let mut out = json!({
                        "ok": false,
                        "op": "start",
                        "session_closed": !cleanup_uncertain,
                        "error": handshake_err,
                    });
                    if cleanup_uncertain {
                        out["cleanup_uncertain"] = json!(true);
                    }
                    if !stderr.is_empty() {
                        out["stderr"] = json!(stderr);
                    }
                    compact_stage_session_response(&mut out);
                    return Ok(Outcome::Tool(out));
                }
                let exchange_res = self
                    .stage_session
                    .as_mut()
                    .unwrap()
                    .exchange("start", request, deadline, cancel)
                    .await;
                match exchange_res {
                    Ok(mut resp) => {
                        let started_ok = resp.get("ok").and_then(Value::as_bool) == Some(true);
                        if started_ok {
                            if let Some(obj) = resp.as_object_mut() {
                                obj.insert("source".into(), json!("live"));
                            }
                            let attached = {
                                let proc = self.stage_session.as_ref().unwrap();
                                self.attach_stage_snapshot(&mut resp, proc)
                            };
                            compact_stage_session_response(&mut resp);
                            Ok(match attached {
                                Some(img) => Outcome::ToolWithImages {
                                    result: resp,
                                    images: vec![img],
                                },
                                None => Outcome::Tool(resp),
                            })
                        } else {
                            let proc = self.stage_session.take().unwrap();
                            let cleanup_uncertain = self
                                .begin_stage_teardown(proc, false, teardown_deadline())
                                .await;
                            if let Some(obj) = resp.as_object_mut() {
                                obj.insert("source".into(), json!("live"));
                                if cleanup_uncertain {
                                    obj.insert("cleanup_uncertain".into(), json!(true));
                                }
                            }
                            compact_stage_session_response(&mut resp);
                            Ok(Outcome::Tool(resp))
                        }
                    }
                    Err(err) => {
                        let proc = self.stage_session.take().unwrap();
                        let stderr = proc.stderr_tail();
                        let cleanup_uncertain = self
                            .begin_stage_teardown(proc, false, teardown_deadline())
                            .await;
                        let mut out = err.into_json("start", stderr, cleanup_uncertain);
                        compact_stage_session_response(&mut out);
                        Ok(Outcome::Tool(out))
                    }
                }
            }
            "close" => {
                if self.stage_session.is_none() {
                    if let Some(mut blocked) = self
                        .drain_and_gate_pending_stage_cleanups(
                            Duration::from_millis(500),
                            Some("close"),
                        )
                        .await
                    {
                        if let Some(obj) = blocked.as_object_mut() {
                            obj.insert("schema_version".into(), json!(1));
                            obj.insert("source".into(), json!("live"));
                            obj.insert("session_closed".into(), json!(false));
                        }
                        return Ok(Outcome::Tool(blocked));
                    }
                    return Ok(Outcome::Tool(json!({
                        "schema_version": 1,
                        "ok": true,
                        "op": "close",
                        "source": "live",
                        "note": "no active stage session",
                    })));
                }
                if self.stage_session.as_mut().unwrap().is_poisoned_or_dead() {
                    let proc = self.stage_session.take().unwrap();
                    let stderr = proc.stderr_tail();
                    let cleanup_uncertain = self
                        .begin_stage_teardown(proc, false, teardown_deadline())
                        .await;
                    let mut out = json!({
                        "schema_version": 1,
                        "ok": !cleanup_uncertain,
                        "op": "close",
                        "source": "live",
                        "session_closed": !cleanup_uncertain,
                        "note": "stage session was already exited or poisoned; cleaned up via supervisor",
                    });
                    if cleanup_uncertain {
                        out["cleanup_uncertain"] = json!(true);
                        out["error"] = json!("stage session supervisor cleanup is unconfirmed");
                    }
                    if !stderr.is_empty() {
                        out["stderr"] = json!(stderr);
                    }
                    compact_stage_session_response(&mut out);
                    return Ok(Outcome::Tool(out));
                }
                // Borrow first so a recoverable rejection (`ok: false`) keeps the
                // active session alive rather than destroying the unsaved take.
                let reply = self
                    .stage_session
                    .as_mut()
                    .unwrap()
                    .exchange("close", request, deadline, cancel)
                    .await;
                match reply {
                    Ok(mut resp) => {
                        let closed_ok = resp.get("ok").and_then(Value::as_bool) == Some(true);
                        if closed_ok {
                            let proc = self.stage_session.take().unwrap();
                            let cleanup_uncertain = self
                                .begin_stage_teardown(proc, true, teardown_deadline())
                                .await;
                            if let Some(obj) = resp.as_object_mut() {
                                obj.insert("source".into(), json!("live"));
                                if cleanup_uncertain {
                                    obj.insert("ok".into(), json!(false));
                                    obj.insert("cleanup_uncertain".into(), json!(true));
                                    obj.insert(
                                        "error".into(),
                                        json!(
                                            "stage session close replied ok, but supervisor descendant teardown is unconfirmed"
                                        ),
                                    );
                                }
                            }
                        } else if let Some(obj) = resp.as_object_mut() {
                            obj.insert("source".into(), json!("live"));
                        }
                        compact_stage_session_response(&mut resp);
                        Ok(Outcome::Tool(resp))
                    }
                    Err(err) => {
                        let proc = self.stage_session.take().unwrap();
                        let stderr = proc.stderr_tail();
                        let cleanup_uncertain = self
                            .begin_stage_teardown(proc, false, teardown_deadline())
                            .await;
                        let mut out = err.into_json("close", stderr, cleanup_uncertain);
                        compact_stage_session_response(&mut out);
                        Ok(Outcome::Tool(out))
                    }
                }
            }
            _ => {
                if self.stage_session.is_none() {
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "op": op,
                        "error": "no active stage session; call spacewars_stage_session with op='start' first",
                    })));
                }
                if self.stage_session.as_mut().unwrap().is_poisoned_or_dead() {
                    let proc = self.stage_session.take().unwrap();
                    let stderr = proc.stderr_tail();
                    let cleanup_uncertain = self
                        .begin_stage_teardown(proc, false, teardown_deadline())
                        .await;
                    let mut out = json!({
                        "ok": false,
                        "op": op,
                        "session_closed": true,
                        "error": "stage session exited unexpectedly or was poisoned by an earlier interrupted call; call op='start' to begin a new session",
                    });
                    if cleanup_uncertain {
                        out["cleanup_uncertain"] = json!(true);
                    }
                    if !stderr.is_empty() {
                        out["stderr"] = json!(stderr);
                    }
                    compact_stage_session_response(&mut out);
                    return Ok(Outcome::Tool(out));
                }
                let exchange_res = self
                    .stage_session
                    .as_mut()
                    .unwrap()
                    .exchange(op, request, deadline, cancel)
                    .await;
                match exchange_res {
                    Ok(mut resp) => {
                        if let Some(obj) = resp.as_object_mut() {
                            obj.insert("source".into(), json!("live"));
                        }
                        let attached = {
                            let proc = self.stage_session.as_ref().unwrap();
                            self.attach_stage_snapshot(&mut resp, proc)
                        };
                        compact_stage_session_response(&mut resp);
                        Ok(match attached {
                            Some(img) => Outcome::ToolWithImages {
                                result: resp,
                                images: vec![img],
                            },
                            None => Outcome::Tool(resp),
                        })
                    }
                    Err(err) => {
                        let proc = self.stage_session.take().unwrap();
                        let stderr = proc.stderr_tail();
                        let cleanup_uncertain = self
                            .begin_stage_teardown(proc, false, teardown_deadline())
                            .await;
                        let mut out = err.into_json(op, stderr, cleanup_uncertain);
                        compact_stage_session_response(&mut out);
                        Ok(Outcome::Tool(out))
                    }
                }
            }
        }
    }

    fn attach_stage_snapshot(
        &self,
        resp: &mut Value,
        proc: &StageSessionProcess,
    ) -> Option<ImageAttachment> {
        // N2: Never trust engine-supplied `snapshot_image` metadata; only
        // Playtime inserts `snapshot_image` after local verification.
        if let Some(obj) = resp.as_object_mut() {
            obj.remove("snapshot_image");
        }
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let path_str = resp
            .get("snapshot_path")
            .and_then(Value::as_str)?
            .to_owned();
        let file = match proc.open_snapshot_file(Path::new(&path_str)) {
            Ok(f) => f,
            Err(error) => {
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert("snapshot_attach_error".into(), json!(error));
                }
                return None;
            }
        };
        let mut png = Vec::new();
        if let Err(error) = file
            .take((MAX_STAGE_SNAPSHOT_PNG_BYTES + 1) as u64)
            .read_to_end(&mut png)
        {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert(
                    "snapshot_attach_error".into(),
                    json!(format!("failed reading snapshot {path_str}: {error}")),
                );
            }
            return None;
        }
        if png.is_empty() || png.len() > MAX_STAGE_SNAPSHOT_PNG_BYTES {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert(
                    "snapshot_attach_error".into(),
                    json!(format!(
                        "snapshot size {} bytes out of range (1..={MAX_STAGE_SNAPSHOT_PNG_BYTES})",
                        png.len()
                    )),
                );
            }
            return None;
        }
        let (w, h) = match decode_validated_png_dimensions(&png) {
            Ok(dims) => dims,
            Err(error) => {
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert("snapshot_attach_error".into(), json!(error));
                }
                return None;
            }
        };
        let tick = resp.get("sim_tick").and_then(Value::as_u64);
        let secs = resp.get("sim_seconds").and_then(Value::as_f64);
        let label = match (tick, secs) {
            (Some(t), Some(s)) => format!("Space Wars stage snapshot (tick {t}, {s:.2}s)"),
            (Some(t), None) => format!("Space Wars stage snapshot (tick {t})"),
            _ => "Space Wars stage snapshot".into(),
        };
        let img =
            match ImageAttachment::from_bytes("image/png", &png, Some(w), Some(h), Some(label)) {
                Ok(img) => img,
                Err(error) => {
                    if let Some(obj) = resp.as_object_mut() {
                        obj.insert("snapshot_attach_error".into(), json!(error.0));
                    }
                    return None;
                }
            };
        self.save_tool_image(&img.sha256, "png", &png);
        if let Some(obj) = resp.as_object_mut() {
            obj.insert(
                "snapshot_image".into(),
                json!({
                    "width": w,
                    "height": h,
                    "bytes": png.len(),
                    "sha256": img.sha256,
                }),
            );
        }
        Some(img)
    }

    fn tool_stage_session_sim(&mut self, args: &Value, get_schema: bool) -> Result<Outcome> {
        if get_schema {
            return Ok(Outcome::Tool(json!({
                "ok": true,
                "source": "simulated",
                "authoritative": false,
                "note": "Simulated summary only; run live against `engine-client --stage-session-schema` for the authoritative protocol guide.",
                "data": {
                    "schema_version": 1,
                    "ops": ["start", "cue", "step", "snapshot", "state", "bookmark", "rewind", "finish", "close"],
                    "playtime_constraints": stage_session_playtime_constraints(),
                }
            })));
        }
        let Some(request) = args.get("request").filter(|v| v.is_object()) else {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "source": "simulated",
                "error": "spacewars_stage_session requires `request` unless get_schema=true",
            })));
        };
        let Some(req_obj) = request.as_object() else {
            unreachable!();
        };
        let Some(op) = req_obj.get("op").and_then(Value::as_str) else {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "source": "simulated",
                "error": "spacewars_stage_session request requires string field `op`",
            })));
        };
        if matches!(op, "close" | "state" | "snapshot") && req_obj.len() > 1 {
            return Ok(Outcome::Tool(json!({
                "schema_version": 1,
                "ok": false,
                "op": op,
                "source": "simulated",
                "error": format!("spacewars_stage_session op {op:?} does not accept additional fields"),
            })));
        }

        let want_snapshot = op == "snapshot"
            || request
                .get("snapshot")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let sim = self.sim.as_mut().unwrap();

        let (mut resp, should_attach_img) = match op {
            "start" => {
                if sim.stage_session.is_some() {
                    return Ok(Outcome::Tool(json!({
                        "schema_version": 1,
                        "ok": false,
                        "op": "start",
                        "source": "simulated",
                        "error": "a stage session is already active; call op='rewind' or op='close' before starting another",
                    })));
                }
                let title = request
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Stage Play")
                    .to_owned();
                let scenario = request
                    .get("scenario")
                    .and_then(Value::as_str)
                    .unwrap_or("clock")
                    .to_owned();
                let max_duration_seconds = request
                    .get("max_duration_seconds")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(180.0)
                    .clamp(1.0, 180.0);
                let mut stage_sim = Box::new(SimSpacewars {
                    screen: "gameplay".into(),
                    scenario: scenario.clone(),
                    sim_tick: 0,
                    frame_id: 0,
                    clock_lifecycle: "idle".into(),
                    clock_event: None,
                    clock_phase: None,
                    ..SimSpacewars::default()
                });
                let scene = stage_sim.scene_state_json();
                stage_sim.stage_session = None;
                sim.stage_session = Some(SimStageSession {
                    title,
                    scenario,
                    max_duration_seconds,
                    sim_tick: 0,
                    stage_sim,
                    history: Vec::new(),
                    bookmarks: BTreeMap::new(),
                });
                (
                    json!({
                        "schema_version": 1,
                        "ok": true,
                        "op": "start",
                        "source": "simulated",
                        "authoritative": false,
                        "sim_tick": 0,
                        "sim_seconds": 0.0,
                        "history_len": 0,
                        "bookmarks": [],
                        "scene": scene,
                    }),
                    want_snapshot,
                )
            }
            "close" => {
                sim.stage_session = None;
                return Ok(Outcome::Tool(json!({
                    "schema_version": 1,
                    "ok": true,
                    "op": "close",
                    "source": "simulated",
                })));
            }
            _ => {
                let Some(sess) = sim.stage_session.as_mut() else {
                    return Ok(Outcome::Tool(json!({
                        "schema_version": 1,
                        "ok": false,
                        "op": op,
                        "source": "simulated",
                        "error": "no active stage session; call op='start' first",
                    })));
                };
                match op {
                    "cue" => {
                        let single_beat = request.get("beat").filter(|v| !v.is_null());
                        let beats_arr = request.get("beats").and_then(Value::as_array);
                        if request.get("beats").is_some()
                            && !request.get("beats").is_some_and(Value::is_null)
                            && beats_arr.is_none()
                        {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "cue",
                                "source": "simulated",
                                "error": "cue `beats` must be an array of beat objects",
                            })));
                        }
                        if single_beat.is_some() && beats_arr.is_some_and(|a| !a.is_empty()) {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "cue",
                                "source": "simulated",
                                "error": "cue cannot set both `beat` and `beats`",
                            })));
                        }
                        let mut beats: Vec<&Value> = Vec::new();
                        if let Some(b) = single_beat {
                            beats.push(b);
                        } else if let Some(arr) = beats_arr {
                            beats.extend(arr.iter());
                        }
                        if beats.is_empty() || beats.len() > 32 {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "cue",
                                "source": "simulated",
                                "error": "cue requires `beat` or `beats` with 1..=32 entries",
                            })));
                        }
                        // N5: validate engine StageBeat discriminator (`"type"`) and
                        // mirror timing advance for `hold` beats.
                        let mut planned: Vec<(u64, String)> = Vec::with_capacity(beats.len());
                        for beat in &beats {
                            let Some(obj) = beat.as_object() else {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "cue",
                                    "source": "simulated",
                                    "error": "each cue beat must be a JSON object with string `type`",
                                })));
                            };
                            let Some(kind) = obj.get("type").and_then(Value::as_str) else {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "cue",
                                    "source": "simulated",
                                    "error": "each cue beat requires string discriminator `type` (e.g. 'hold', 'caption', 'direct', 'say', 'trigger')",
                                })));
                            };
                            if !matches!(
                                kind,
                                "caption"
                                    | "trigger"
                                    | "direct"
                                    | "say"
                                    | "clear"
                                    | "brain"
                                    | "wait"
                                    | "hold"
                                    | "parallel"
                            ) {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "cue",
                                    "source": "simulated",
                                    "error": format!("unsupported StageBeat type {kind:?}"),
                                })));
                            }
                            let delta = if kind == "hold" {
                                let Some(secs) = obj
                                    .get("seconds")
                                    .and_then(Value::as_f64)
                                    .filter(|v| v.is_finite() && *v > 0.0 && *v <= 180.0)
                                else {
                                    return Ok(Outcome::Tool(json!({
                                        "schema_version": 1,
                                        "ok": false,
                                        "op": "cue",
                                        "source": "simulated",
                                        "error": "hold beat requires finite `seconds` in (0.0, 180.0]",
                                    })));
                                };
                                (secs * 60.0).round().max(1.0) as u64
                            } else {
                                0
                            };
                            planned.push((delta, kind.to_owned()));
                        }
                        let max_stage_ticks =
                            (sess.max_duration_seconds * 60.0).round().max(1.0) as u64;
                        let total_delta: u64 = planned
                            .iter()
                            .fold(0u64, |acc, (d, _)| acc.saturating_add(*d));
                        if sess.sim_tick.saturating_add(total_delta) > max_stage_ticks {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "cue",
                                "source": "simulated",
                                "error": format!(
                                    "cue batch would advance to tick {} exceeding max_duration_seconds ({:.2}s / {} ticks)",
                                    sess.sim_tick.saturating_add(total_delta),
                                    sess.max_duration_seconds,
                                    max_stage_ticks
                                ),
                            })));
                        }
                        for (idx, (delta, kind)) in planned.into_iter().enumerate() {
                            let s0 = sess.sim_tick;
                            sess.sim_tick = sess.sim_tick.saturating_add(delta);
                            sess.stage_sim.sim_tick = sess.sim_tick;
                            sess.stage_sim.frame_id = sess.sim_tick;
                            sess.history
                                .push((s0, sess.sim_tick, format!("cue:{kind}#{idx}")));
                        }
                        (
                            json!({
                                "schema_version": 1,
                                "ok": true,
                                "op": "cue",
                                "source": "simulated",
                                "sim_tick": sess.sim_tick,
                                "sim_seconds": sess.sim_tick as f64 / 60.0,
                                "history_len": sess.history.len(),
                            }),
                            want_snapshot,
                        )
                    }
                    "step" => {
                        let has_ticks = request.get("ticks").is_some_and(|v| !v.is_null());
                        let has_seconds = request.get("seconds").is_some_and(|v| !v.is_null());
                        let has_until = request.get("until").is_some_and(|v| !v.is_null());
                        if request.get("until").is_some_and(Value::is_null) {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "step",
                                "source": "simulated",
                                "error": "step `until` must be a condition object, not null",
                            })));
                        }
                        let modes = usize::from(has_ticks)
                            + usize::from(has_seconds)
                            + usize::from(has_until);
                        if modes != 1 {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "step",
                                "source": "simulated",
                                "error": "step requires exactly one of `ticks`, `seconds`, or `until`",
                            })));
                        }
                        if let Some(to) = request.get("timeout_seconds") {
                            if !has_until {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "step",
                                    "source": "simulated",
                                    "error": "step `timeout_seconds` is only valid with `until`",
                                })));
                            }
                            if !to
                                .as_f64()
                                .is_some_and(|v| v.is_finite() && (0.05..=180.0).contains(&v))
                            {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "step",
                                    "source": "simulated",
                                    "error": "step `timeout_seconds` must be finite and in 0.05..=180.0",
                                })));
                            }
                        }
                        if has_until && !request["until"].is_object() {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "step",
                                "source": "simulated",
                                "error": "step `until` must be a JSON object",
                            })));
                        }
                        let max_stage_ticks =
                            (sess.max_duration_seconds * 60.0).round().max(1.0) as u64;
                        let remaining_stage_ticks = max_stage_ticks.saturating_sub(sess.sim_tick);
                        let delta = if let Some(t) = request.get("ticks") {
                            let Some(ticks) = t.as_u64().filter(|&v| (1..=10_800).contains(&v))
                            else {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "step",
                                    "source": "simulated",
                                    "error": "step `ticks` must be an integer in 1..=10800",
                                })));
                            };
                            if ticks > remaining_stage_ticks {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "step",
                                    "source": "simulated",
                                    "error": format!(
                                        "step of {ticks} ticks exceeds remaining stage duration ({remaining_stage_ticks} ticks left of {max_stage_ticks})"
                                    ),
                                })));
                            }
                            ticks
                        } else if let Some(s) = request.get("seconds") {
                            let Some(secs) = s
                                .as_f64()
                                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 180.0)
                            else {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "step",
                                    "source": "simulated",
                                    "error": "step `seconds` must be finite and in (0.0, 180.0]",
                                })));
                            };
                            let ticks = (secs * 60.0).round().max(1.0) as u64;
                            if ticks > remaining_stage_ticks {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "step",
                                    "source": "simulated",
                                    "error": format!(
                                        "step of {secs:.2}s ({ticks} ticks) exceeds remaining stage duration ({remaining_stage_ticks} ticks left of {max_stage_ticks})"
                                    ),
                                })));
                            }
                            ticks
                        } else {
                            // N5: match live Space Wars `STAGE_SESSION_DEFAULT_STEP_TIMEOUT_SECONDS` (15.0s)
                            // and bound simulated conditional progression by the requested timeout and
                            // remaining stage duration (`max_duration_seconds * 60`).
                            let max_secs = request
                                .get("timeout_seconds")
                                .and_then(Value::as_f64)
                                .unwrap_or(15.0);
                            let requested_ticks = (max_secs * 60.0).round().max(1.0) as u64;
                            requested_ticks.min(10_800).min(remaining_stage_ticks)
                        };
                        let start_tick = sess.sim_tick;
                        sess.sim_tick = sess.sim_tick.saturating_add(delta);
                        sess.stage_sim.sim_tick = sess.sim_tick;
                        sess.stage_sim.frame_id = sess.sim_tick;
                        sess.history
                            .push((start_tick, sess.sim_tick, format!("step({delta})")));
                        let mut step_resp = json!({
                            "schema_version": 1,
                            "ok": true,
                            "op": "step",
                            "source": "simulated",
                            "sim_tick": sess.sim_tick,
                            "sim_seconds": sess.sim_tick as f64 / 60.0,
                            "history_len": sess.history.len(),
                        });
                        if has_until {
                            step_resp["authoritative"] = json!(false);
                            step_resp["condition_matched"] = Value::Null;
                        }
                        (step_resp, want_snapshot)
                    }
                    "bookmark" => {
                        let name = request
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("mark")
                            .to_owned();
                        sess.bookmarks
                            .insert(name, (sess.sim_tick, sess.history.len()));
                        let bms: Vec<Value> = sess
                            .bookmarks
                            .iter()
                            .map(|(k, (t, e))| json!({"name": k, "sim_tick": t, "entry_count": e}))
                            .collect();
                        (
                            json!({
                                "schema_version": 1,
                                "ok": true,
                                "op": "bookmark",
                                "source": "simulated",
                                "sim_tick": sess.sim_tick,
                                "sim_seconds": sess.sim_tick as f64 / 60.0,
                                "history_len": sess.history.len(),
                                "bookmarks": bms,
                            }),
                            false,
                        )
                    }
                    "rewind" => {
                        let modes = usize::from(request.get("back_ticks").is_some())
                            + usize::from(request.get("back_seconds").is_some())
                            + usize::from(request.get("to_tick").is_some())
                            + usize::from(request.get("to_seconds").is_some())
                            + usize::from(request.get("to_bookmark").is_some())
                            + usize::from(request.get("undo_entries").is_some());
                        if modes != 1 {
                            return Ok(Outcome::Tool(json!({
                                "schema_version": 1,
                                "ok": false,
                                "op": "rewind",
                                "source": "simulated",
                                "error": "rewind requires exactly one of `back_ticks`, `back_seconds`, `to_tick`, `to_seconds`, `to_bookmark`, or `undo_entries`",
                            })));
                        }
                        let from_tick = sess.sim_tick;
                        let before_len = sess.history.len();
                        let target = if let Some(name) =
                            request.get("to_bookmark").and_then(Value::as_str)
                        {
                            let Some(&(t, len)) = sess.bookmarks.get(name) else {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "rewind",
                                    "source": "simulated",
                                    "error": format!("unknown bookmark {name:?}"),
                                })));
                            };
                            sess.history.truncate(len);
                            t
                        } else if let Some(k) = request.get("undo_entries").and_then(Value::as_u64)
                        {
                            if k == 0 {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "rewind",
                                    "source": "simulated",
                                    "error": "rewind `undo_entries` must be >= 1",
                                })));
                            }
                            let keep = sess.history.len().saturating_sub(k as usize);
                            sess.history.truncate(keep);
                            sess.history.last().map_or(0, |(_, end, _)| *end)
                        } else {
                            let desired = if let Some(bt) =
                                request.get("back_ticks").and_then(Value::as_u64)
                            {
                                if bt == 0 {
                                    return Ok(Outcome::Tool(json!({
                                        "schema_version": 1,
                                        "ok": false,
                                        "op": "rewind",
                                        "source": "simulated",
                                        "error": "rewind `back_ticks` must be >= 1",
                                    })));
                                }
                                sess.sim_tick.saturating_sub(bt)
                            } else if let Some(bs) =
                                request.get("back_seconds").and_then(Value::as_f64)
                            {
                                if !bs.is_finite() || bs <= 0.0 {
                                    return Ok(Outcome::Tool(json!({
                                        "schema_version": 1,
                                        "ok": false,
                                        "op": "rewind",
                                        "source": "simulated",
                                        "error": "rewind `back_seconds` must be finite and > 0",
                                    })));
                                }
                                sess.sim_tick
                                    .saturating_sub((bs * 60.0).round().max(1.0) as u64)
                            } else if let Some(tt) = request.get("to_tick").and_then(Value::as_u64)
                            {
                                if tt > sess.sim_tick {
                                    return Ok(Outcome::Tool(json!({
                                        "schema_version": 1,
                                        "ok": false,
                                        "op": "rewind",
                                        "source": "simulated",
                                        "error": format!("cannot rewind forward to tick {tt} (current tick {})", sess.sim_tick),
                                    })));
                                }
                                tt
                            } else if let Some(ts) =
                                request.get("to_seconds").and_then(Value::as_f64)
                            {
                                if !ts.is_finite() || ts < 0.0 {
                                    return Ok(Outcome::Tool(json!({
                                        "schema_version": 1,
                                        "ok": false,
                                        "op": "rewind",
                                        "source": "simulated",
                                        "error": "rewind `to_seconds` must be finite and >= 0",
                                    })));
                                }
                                let tt = (ts * 60.0).round().max(0.0) as u64;
                                if tt > sess.sim_tick {
                                    return Ok(Outcome::Tool(json!({
                                        "schema_version": 1,
                                        "ok": false,
                                        "op": "rewind",
                                        "source": "simulated",
                                        "error": format!("cannot rewind forward to tick {tt} (current tick {})", sess.sim_tick),
                                    })));
                                }
                                tt
                            } else {
                                return Ok(Outcome::Tool(json!({
                                    "schema_version": 1,
                                    "ok": false,
                                    "op": "rewind",
                                    "source": "simulated",
                                    "error": "invalid rewind selector type",
                                })));
                            };
                            // N5: numeric rewind to tick 0 clears all entries (including
                            // instantaneous tick-0 cues), matching live SessionTimeline.
                            if desired == 0 {
                                sess.history.clear();
                            } else {
                                let mut truncated = Vec::new();
                                for (start, end, label) in sess.history.drain(..) {
                                    if end <= desired {
                                        truncated.push((start, end, label));
                                    } else if start < desired {
                                        truncated.push((start, desired, label));
                                        break;
                                    } else {
                                        break;
                                    }
                                }
                                sess.history = truncated;
                            }
                            desired
                        };
                        sess.sim_tick = target;
                        sess.stage_sim.sim_tick = target;
                        sess.stage_sim.frame_id = target;
                        sess.bookmarks
                            .retain(|_, (t, len)| *t <= target && *len <= sess.history.len());
                        let removed = before_len.saturating_sub(sess.history.len());
                        let bms: Vec<Value> = sess
                            .bookmarks
                            .iter()
                            .map(|(k, (t, e))| json!({"name": k, "sim_tick": t, "entry_count": e}))
                            .collect();
                        (
                            json!({
                                "schema_version": 1,
                                "ok": true,
                                "op": "rewind",
                                "source": "simulated",
                                "rewound_from_tick": from_tick,
                                "entries_removed": removed,
                                "sim_tick": sess.sim_tick,
                                "sim_seconds": sess.sim_tick as f64 / 60.0,
                                "history_len": sess.history.len(),
                                "bookmarks": bms,
                            }),
                            want_snapshot,
                        )
                    }
                    "state" | "snapshot" => {
                        let bms: Vec<Value> = sess
                            .bookmarks
                            .iter()
                            .map(|(k, (t, e))| json!({"name": k, "sim_tick": t, "entry_count": e}))
                            .collect();
                        (
                            json!({
                                "schema_version": 1,
                                "ok": true,
                                "op": op,
                                "source": "simulated",
                                "sim_tick": sess.sim_tick,
                                "sim_seconds": sess.sim_tick as f64 / 60.0,
                                "history_len": sess.history.len(),
                                "bookmarks": bms,
                            }),
                            want_snapshot,
                        )
                    }
                    "finish" => (
                        json!({
                            "schema_version": 1,
                            "ok": true,
                            "op": "finish",
                            "source": "simulated",
                            "authoritative": false,
                            "note": "Simulated acknowledgement only (no MP4 rendered); run live against `engine-client --stage-session` to render video.",
                            "sim_tick": sess.sim_tick,
                            "sim_seconds": sess.sim_tick as f64 / 60.0,
                            "film_result": {
                                "schema_version": 1,
                                "ok": true,
                                "title": sess.title,
                                "scenario": sess.scenario,
                                "output_path": Value::Null,
                            }
                        }),
                        false,
                    ),
                    other => {
                        return Ok(Outcome::Tool(json!({
                            "schema_version": 1,
                            "ok": false,
                            "op": other,
                            "source": "simulated",
                            "error": format!("unsupported stage session op {other:?}"),
                        })));
                    }
                }
            }
        };

        if let Some(obj) = resp.as_object_mut()
            && !obj.contains_key("scene")
            && let Some(sess) = sim.stage_session.as_mut()
        {
            sess.stage_sim.sim_tick = sess.sim_tick;
            sess.stage_sim.frame_id = sess.sim_tick;
            obj.insert("scene".into(), sess.stage_sim.scene_state_json());
        }

        if should_attach_img {
            // N5: Render simulated stage snapshots strictly from the isolated
            // `SimStageSession.stage_sim` state so live-app mutations never leak
            // into a frozen stage session.
            let (png, w, h) = if let Some(sess) = sim.stage_session.as_mut() {
                sess.stage_sim.sim_tick = sess.sim_tick;
                sess.stage_sim.frame_id = sess.sim_tick;
                sess.stage_sim.render_screenshot_png()?
            } else {
                sim.render_screenshot_png()?
            };
            let tick = resp.get("sim_tick").and_then(Value::as_u64).unwrap_or(0);
            let label = format!("Space Wars simulated stage snapshot (tick {tick})");
            let img = ImageAttachment::from_bytes("image/png", &png, Some(w), Some(h), Some(label))
                .map_err(|e| e.0)?;
            self.save_tool_image(&img.sha256, "png", &png);
            if let Some(obj) = resp.as_object_mut() {
                obj.insert(
                    "snapshot_image".into(),
                    json!({
                        "width": w,
                        "height": h,
                        "bytes": png.len(),
                        "sha256": img.sha256,
                    }),
                );
            }
            Ok(Outcome::ToolWithImages {
                result: resp,
                images: vec![img],
            })
        } else {
            Ok(Outcome::Tool(resp))
        }
    }

    async fn tool_screenshot(
        &mut self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        if let Some(sim) = &mut self.sim {
            let (png, w, h) = sim.render_screenshot_png()?;
            let screen = sim.screen.clone();
            let scenario = sim.scenario.clone();
            let clock_event = sim.clock_event.clone();
            let label = match &clock_event {
                Some(ev) => format!("Space Wars ({screen} · {ev})"),
                None => format!("Space Wars ({screen} · {scenario})"),
            };
            let img = ImageAttachment::from_bytes("image/png", &png, Some(w), Some(h), Some(label))
                .map_err(|e| e.0)?;
            self.save_tool_image(&img.sha256, "png", &png);
            return Ok(Outcome::ToolWithImages {
                result: json!({
                    "ok": true,
                    "source": "simulated",
                    "screen": screen,
                    "scenario": scenario,
                    "clock_event": clock_event,
                    "width": w,
                    "height": h,
                    "bytes": png.len(),
                    "sha256": img.sha256,
                }),
                images: vec![img],
            });
        }
        let SpacewarsTarget::Live {
            socket,
            spacewars_cli,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = spacewars_cli.clone();
        let token = playtime_local::Token::generate()?.expose().to_owned();
        let tmp_path = std::env::temp_dir().join(format!("playtime-spacewars-shot-{token}.png"));
        let args = vec![
            "--socket".to_owned(),
            socket.display().to_string(),
            "screenshot".to_owned(),
            tmp_path.display().to_string(),
        ];
        let res = self
            .run_cli_command(&program, &args, deadline, cancel)
            .await;
        if res["ok"] != true {
            let _ = fs::remove_file(&tmp_path);
            return Ok(Outcome::Tool(res));
        }
        let png = match fs::read(&tmp_path) {
            Ok(bytes) => {
                let _ = fs::remove_file(&tmp_path);
                bytes
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                return Ok(Outcome::Tool(json!({
                    "ok": false,
                    "error": format!("spacewars-cli screenshot succeeded but PNG could not be read: {err}"),
                })));
            }
        };
        let Some((w, h)) = png_dimensions(&png) else {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": "captured screenshot is not a valid PNG image",
                "bytes": png.len(),
            })));
        };
        let img = ImageAttachment::from_bytes(
            "image/png",
            &png,
            Some(w),
            Some(h),
            Some("Space Wars screenshot".into()),
        )
        .map_err(|e| e.0)?;
        self.save_tool_image(&img.sha256, "png", &png);
        Ok(Outcome::ToolWithImages {
            result: json!({
                "ok": true,
                "source": "live",
                "width": w,
                "height": h,
                "bytes": png.len(),
                "sha256": img.sha256,
            }),
            images: vec![img],
        })
    }

    async fn tool_spacewars_readonly(
        &mut self,
        sub_args: &[&str],
        sim_kind: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if let Some(sim) = &self.sim {
            return Ok(match sim_kind {
                "ui_state" => sim.ui_state_json(),
                "host_scenarios" => json!({
                    "ok": true,
                    "source": "simulated",
                    "schema_version": 1,
                    "active_scenario": if sim.screen.starts_with("launcher") { Value::Null } else { json!(sim.scenario) },
                    "selected_scenario": sim.scenario,
                    "scenarios": [
                        {"id": "clock", "display_name": "Clock", "category": "main", "supports_clock_controls": true, "supports_benchmark": false, "active": sim.scenario == "clock", "selected": sim.scenario == "clock"},
                        {"id": "spacewars", "display_name": "Space-Wars", "category": "main", "supports_clock_controls": false, "supports_benchmark": true, "active": sim.scenario == "spacewars", "selected": sim.scenario == "spacewars"},
                        {"id": "spacewars-terrain-combat", "display_name": "Material Combat", "category": "extra", "supports_clock_controls": false, "supports_benchmark": false, "active": sim.scenario == "spacewars-terrain-combat", "selected": sim.scenario == "spacewars-terrain-combat"},
                        {"id": "spaceling-lab", "display_name": "Spaceling Lab", "category": "extra", "supports_clock_controls": false, "supports_benchmark": false, "active": sim.scenario == "spaceling-lab", "selected": sim.scenario == "spaceling-lab"},
                        {"id": "clock-launch", "display_name": "Clock Launch", "category": "extra", "supports_clock_controls": true, "supports_benchmark": false, "active": sim.scenario == "clock-launch", "selected": sim.scenario == "clock-launch"},
                    ],
                }),
                "clock_state" => sim.clock_state_json(),
                "clock_events" => json!({
                    "ok": true,
                    "source": "simulated",
                    "events": CLOCK_EVENTS.iter().map(|id| json!({"id": id, "enabled": true})).collect::<Vec<_>>(),
                }),
                "scene_state" => json!({
                    "ok": true,
                    "source": "simulated",
                    "data": sim.scene_state_json(),
                }),
                _ => json!({"ok": false, "error": "unsupported simulated query"}),
            });
        }
        let SpacewarsTarget::Live {
            socket,
            spacewars_cli,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = spacewars_cli.clone();
        let mut args = vec!["--socket".to_owned(), socket.display().to_string()];
        args.extend(sub_args.iter().map(|s| (*s).to_owned()));
        let mut out = self
            .run_cli_command(&program, &args, deadline, cancel)
            .await;
        match sim_kind {
            "clock_state" => compact_clock_state_response(&mut out),
            "clock_events" => compact_clock_events_response(&mut out),
            _ => {}
        }
        Ok(out)
    }

    async fn tool_ui_wait(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut sub_args = vec!["ui".to_owned(), "wait".to_owned(), "--json".to_owned()];
        if let Some(screen) = args.get("screen").and_then(Value::as_str) {
            sub_args.push("--screen".into());
            sub_args.push(screen.into());
        }
        if let Some(scenario) = args.get("scenario").and_then(Value::as_str) {
            sub_args.push("--scenario".into());
            sub_args.push(scenario.into());
        }
        if let Some(rev) = args.get("revision_after").and_then(Value::as_u64) {
            sub_args.push("--revision-after".into());
            sub_args.push(rev.to_string());
        }
        if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
            sub_args.push("--timeout".into());
            sub_args.push(format!("{t}s"));
        }
        if let Some(sim) = &self.sim {
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "matched": true,
                "state": sim.ui_state_json(),
            }));
        }
        let SpacewarsTarget::Live {
            socket,
            spacewars_cli,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = spacewars_cli.clone();
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        Ok(self
            .run_cli_command(&program, &full, deadline, cancel)
            .await)
    }

    async fn tool_clock_wait(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut sub_args = vec!["clock".to_owned(), "wait".to_owned(), "--json".to_owned()];
        if let Some(lifecycle) = args.get("lifecycle").and_then(Value::as_str) {
            sub_args.push("--lifecycle".into());
            sub_args.push(lifecycle.into());
        }
        if let Some(phase) = args.get("phase").and_then(Value::as_str) {
            sub_args.push("--phase".into());
            sub_args.push(phase.into());
        }
        if let Some(event) = args.get("event").and_then(Value::as_str) {
            sub_args.push("--event".into());
            sub_args.push(event.into());
        }
        if let Some(event_id) = args.get("event_id").and_then(Value::as_u64) {
            sub_args.push("--event-id".into());
            sub_args.push(event_id.to_string());
        }
        if let Some(ticks) = args.get("min_phase_tick").and_then(Value::as_u64) {
            sub_args.push("--min-phase-tick".into());
            sub_args.push(ticks.to_string());
        }
        if let Some(rev) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
            sub_args.push("--expect-scenario-revision".into());
            sub_args.push(rev.to_string());
        }
        if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
            sub_args.push("--timeout".into());
            sub_args.push(format!("{t}s"));
        }
        if let Some(sim) = &self.sim {
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "matched": true,
                "state": sim.clock_state_json(),
            }));
        }
        let SpacewarsTarget::Live {
            socket,
            spacewars_cli,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = spacewars_cli.clone();
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        let mut out = self
            .run_cli_command(&program, &full, deadline, cancel)
            .await;
        compact_clock_state_response(&mut out);
        Ok(out)
    }

    async fn tool_scene_wait(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut sub_args = vec!["scene".to_owned(), "wait".to_owned(), "--json".to_owned()];
        if let Some(any_val) = args.get("any").and_then(Value::as_array) {
            let any_json = serde_json::to_string(&json!({ "any": any_val }))?;
            sub_args.push(format!("--any-json={any_json}"));
        } else {
            if let Some(scenario) = args.get("scenario").and_then(Value::as_str) {
                sub_args.push(format!("--scenario={scenario}"));
            }
            if let Some(actor) = args.get("actor").and_then(Value::as_str) {
                sub_args.push(format!("--actor={actor}"));
            }
            if let Some(absent) = args.get("actor_absent").and_then(Value::as_str) {
                sub_args.push(format!("--actor-absent={absent}"));
            }
            if let Some(posture) = args.get("posture").and_then(Value::as_str) {
                sub_args.push(format!("--posture={posture}"));
            }
            if let Some(controller) = args.get("controller").and_then(Value::as_str) {
                sub_args.push(format!("--controller={controller}"));
            }
            if args.get("human_takeover").and_then(Value::as_bool) == Some(true) {
                sub_args.push("--human-takeover".into());
            }
            if let Some(brain) = args.get("brain").and_then(Value::as_str) {
                sub_args.push(format!("--brain={brain}"));
            }
            if let Some(event) = args.get("event").and_then(Value::as_str) {
                sub_args.push(format!("--event={event}"));
            }
            if args.get("event_idle").and_then(Value::as_bool) == Some(true) {
                sub_args.push("--event-idle".into());
            }
            if args.get("speech_idle").and_then(Value::as_bool) == Some(true) {
                sub_args.push("--speech-idle".into());
            }
            if let Some(owner) = args.get("planet_owner").and_then(Value::as_str) {
                sub_args.push(format!("--planet-owner={owner}"));
            }
            if let Some(match_over) = args.get("match_over").and_then(Value::as_bool) {
                sub_args.push(format!(
                    "--match-over={}",
                    if match_over { "true" } else { "false" }
                ));
            }
            if let Some(lease_id) = args.get("lease_id").and_then(Value::as_u64) {
                sub_args.push("--lease-id".into());
                sub_args.push(lease_id.to_string());
            }
            if let Some(lease_status) = args.get("lease_status").and_then(Value::as_str) {
                sub_args.push(format!("--lease-status={lease_status}"));
            }
            if args.get("lease_terminal").and_then(Value::as_bool) == Some(true) {
                sub_args.push("--lease-terminal".into());
            }
            if let Some(tick_after) = args.get("tick_after").and_then(Value::as_u64) {
                sub_args.push("--tick-after".into());
                sub_args.push(tick_after.to_string());
            }
            if let Some(ticks) = args.get("ticks").and_then(Value::as_u64) {
                sub_args.push("--ticks".into());
                sub_args.push(ticks.to_string());
            }
        }
        if let Some(rev) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
            sub_args.push("--expect-scenario-revision".into());
            sub_args.push(rev.to_string());
        }
        if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
            sub_args.push("--timeout".into());
            sub_args.push(format!("{t}s"));
        }
        if let Some(sim) = &mut self.sim {
            return Ok(simulate_scene_wait(sim, args));
        }
        let SpacewarsTarget::Live {
            socket,
            spacewars_cli,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = spacewars_cli.clone();
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        Ok(self
            .run_cli_command(&program, &full, deadline, cancel)
            .await)
    }

    async fn tool_app_mutation(
        &mut self,
        name: &str,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let (sub_args, summary) = build_app_mutation_cli(name, args)?;
        if !self.allow_app_control {
            return Ok(json!({
                "ok": false,
                "pending_confirmation": true,
                "vetoed": true,
                "category": "app_control",
                "reason": "app_control_disabled",
                "tool": name,
                "summary": summary,
                "cli_program": "spacewars-cli",
                "cli_args": sub_args,
                "display_command": format!("spacewars-cli {}", format_cli_preview(&sub_args)),
                "args": args,
            }));
        }
        if let Some(sim) = &mut self.sim {
            return Ok(apply_sim_app_mutation(sim, name, args));
        }
        let SpacewarsTarget::Live {
            socket,
            spacewars_cli,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = spacewars_cli.clone();
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        let mut out = self
            .run_cli_command(&program, &full, deadline, cancel)
            .await;
        if matches!(
            name,
            "spacewars_clock_trigger" | "spacewars_clock_message" | "spacewars_clock_presents"
        ) {
            compact_clock_state_response(&mut out);
        }
        Ok(out)
    }

    async fn tool_training_queue_list(
        &mut self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if let Some(sim) = &self.sim {
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "authority": {
                    "allow_app_control": self.allow_app_control,
                    "allow_training_mutations": self.allow_training_mutations,
                },
                "data": sim.queue_list_json(),
            }));
        }
        let SpacewarsTarget::Live {
            training_remote,
            engine_agent,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = engine_agent.clone();
        let training_remote = training_remote.clone();
        let mut args = vec![
            "queue".to_owned(),
            "list".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        if let Some(ref remote) = training_remote {
            args.push("--remote".into());
            args.push(remote.clone());
        }
        let mut out = self
            .run_cli_command(&program, &args, deadline, cancel)
            .await;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("training_remote".into(), json!(training_remote));
            obj.insert(
                "authority".into(),
                json!({
                    "allow_app_control": self.allow_app_control,
                    "allow_training_mutations": self.allow_training_mutations,
                }),
            );
            obj.insert(
                "note".into(),
                json!(
                    "run_dir_path is a server-side path on training_remote (not local). Use training_run_inspect with a job label (e.g. 'smb-v1') for current case_mix, promotion history, and behavior."
                ),
            );
        }
        Ok(out)
    }

    async fn tool_training_runs_list(
        &mut self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if let Some(sim) = &self.sim {
            let runs: Vec<Value> = sim
                .jobs
                .iter()
                .map(|j| {
                    json!({
                        "name": format!("managed/run-{}-sim", j.name),
                        "queue_id": j.id,
                        "label": j.name,
                        "queue_status": j.status,
                        "task": j.recipe,
                        "state": if j.status == "running" { "running" } else { "paused" },
                        "completed_generations": j.generations_done,
                        "target_generations": j.generations_target,
                        "is_live": j.status == "running",
                        "is_managed": true,
                        "curriculum_tier": 1,
                        "mix_label": "Auto",
                    })
                })
                .collect();
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "data": {
                    "host": "sim-framework",
                    "runs": runs,
                }
            }));
        }
        let SpacewarsTarget::Live {
            training_remote,
            engine_agent,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = engine_agent.clone();
        let mut args = vec![
            "queue".to_owned(),
            "runs".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        if let Some(remote) = training_remote {
            args.push("--remote".into());
            args.push(remote.clone());
        }
        Ok(self
            .run_cli_command(&program, &args, deadline, cancel)
            .await)
    }

    async fn tool_training_run_inspect(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let Some(run) = args
            .get("run")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(json!({
                "ok": false,
                "error": "training_run_inspect requires a non-empty run label or name",
            }));
        };
        let last = args
            .get("last")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 50);
        if let Some(sim) = &self.sim {
            let job = sim
                .jobs
                .iter()
                .find(|j| j.name == run || j.id.to_string() == run.trim_start_matches('#'))
                .or_else(|| sim.jobs.first());
            let (name, task, done, target) = match job {
                Some(j) => (
                    j.name.as_str(),
                    j.recipe.as_str(),
                    j.generations_done,
                    j.generations_target,
                ),
                None => (run, "nes-smb", 0, 8000),
            };
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "data": {
                    "host": "sim-framework",
                    "run_name": format!("managed/run-{name}-sim"),
                    "label": name,
                    "task": task,
                    "completed_generations": done,
                    "target_generations": target,
                    "current_tier": 1,
                    "current_case_mix": ["smb-1-2"],
                    "phase": "plateau",
                    "champion_generation": done.saturating_sub(8),
                    "stagnation_generations": 8,
                    "robust_promotions": 12,
                    "latest_generation": {
                        "generation": done,
                        "best_terms": {"Clears": 1.0, "Zones": 10.0, "Distance": 2722.0},
                        "behavior": {"run_b_fraction": 0.99, "death_fraction": 0.81, "jump_press_hz": 1.2}
                    }
                }
            }));
        }
        let SpacewarsTarget::Live {
            training_remote,
            engine_agent,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = engine_agent.clone();
        let mut cli_args = vec![
            "queue".to_owned(),
            "inspect".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "--last".to_owned(),
            last.to_string(),
        ];
        if let Some(remote) = training_remote {
            cli_args.push("--remote".into());
            cli_args.push(remote.clone());
        }
        cli_args.push("--".into());
        cli_args.push(run.to_owned());
        Ok(self
            .run_cli_command(&program, &cli_args, deadline, cancel)
            .await)
    }

    async fn tool_training_brain_list(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if self.sim.is_some() {
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "data": [
                    {"slug": "clock-duck-v18", "organism": "duck-clock", "tier": "2d"},
                    {"slug": "clock-crow-v4", "organism": "crow-clock", "tier": "1"},
                    {"slug": "clock-tank-v3", "organism": "tank-clock", "tier": "1"}
                ]
            }));
        }
        let SpacewarsTarget::Live {
            training_remote,
            engine_agent,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = engine_agent.clone();
        let has_remote = training_remote.is_some();
        let mut cli_args = vec![
            "brain".to_owned(),
            "list".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        if let Some(lib) = args.get("library").and_then(Value::as_str) {
            cli_args.push("--library".into());
            cli_args.push(lib.into());
        }
        let mut out = self
            .run_cli_command(&program, &cli_args, deadline, cancel)
            .await;
        if let Some(obj) = out.as_object_mut()
            && obj
                .get("data")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            && has_remote
        {
            obj.insert(
                "note".into(),
                json!("Local workstation C3 brain library is empty; brains promoted on the remote trainer are stored on the remote host."),
            );
        }
        Ok(out)
    }

    async fn tool_training_analyze(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let targets: Vec<String> = args
            .get("runs")
            .or_else(|| args.get("directories"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if targets.is_empty() {
            return Ok(json!({
                "ok": false,
                "error": "training_analyze requires at least one run label/name or directory",
            }));
        }
        let force_local = args.get("local").and_then(Value::as_bool) == Some(true);
        if self.sim.is_some() {
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "runs": targets,
                "mode": if force_local { "local" } else { "remote" },
                "data": {
                    "summary": "Simulated analysis report: champion clears held-out suite cleanly vs random baseline."
                }
            }));
        }
        let SpacewarsTarget::Live {
            training_remote,
            engine_agent,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = engine_agent.clone();
        let mut cli_args = vec![
            "analyze".to_owned(),
            "--format".to_owned(),
            "table".to_owned(),
        ];
        let use_remote = !force_local && training_remote.is_some();
        if let Some(remote) = training_remote.as_ref().filter(|_| use_remote) {
            cli_args.push("--remote".into());
            cli_args.push(remote.clone());
        }
        if let Some(suite) = args.get("suite").and_then(Value::as_str) {
            cli_args.push("--suite".into());
            cli_args.push(suite.into());
        }
        if let Some(pattern) = args.get("pattern").and_then(Value::as_str) {
            cli_args.push("--pattern".into());
            cli_args.push(pattern.into());
        }
        if let Some(seed) = args.get("seed").and_then(Value::as_u64) {
            cli_args.push("--seed".into());
            cli_args.push(seed.to_string());
        }
        if let Some(cases) = args.get("cases").and_then(Value::as_u64) {
            cli_args.push("--cases".into());
            cli_args.push(cases.to_string());
        }
        if let Some(pop) = args.get("population_sample").and_then(Value::as_u64) {
            cli_args.push("--population-sample".into());
            cli_args.push(pop.to_string());
        }
        if let Some(arch) = args.get("archive_points").and_then(Value::as_u64) {
            cli_args.push("--archive-points".into());
            cli_args.push(arch.to_string());
        }
        if let Some(untrained) = args.get("untrained").and_then(Value::as_u64) {
            cli_args.push("--untrained".into());
            cli_args.push(untrained.to_string());
        }
        if args.get("no_lesions").and_then(Value::as_bool) == Some(true) {
            cli_args.push("--no-lesions".into());
        }
        if !use_remote && let Some(rom) = args.get("rom").and_then(Value::as_str) {
            cli_args.push("--rom".into());
            cli_args.push(rom.into());
        }
        cli_args.push("--".into());
        cli_args.extend(targets);
        let mut out = self
            .run_cli_command(&program, &cli_args, deadline, cancel)
            .await;
        if let Some(obj) = out.as_object_mut()
            && obj.get("timed_out") == Some(&Value::Bool(true))
        {
            obj.insert(
                "hint".into(),
                json!(
                    "Remote analysis exceeded the tool time budget. For faster results (especially NES runs), retry with no_lesions=true, cases=2, population_sample=4, archive_points=2, untrained=2 — or use training_run_inspect for instant history and brain_contract details."
                ),
            );
        }
        Ok(out)
    }

    async fn tool_training_mutation(
        &mut self,
        name: &str,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let (sub_args, summary) = build_training_mutation_cli(name, args)?;
        let remote_display = match &self.target {
            SpacewarsTarget::Live {
                training_remote, ..
            } => training_remote.clone(),
            SpacewarsTarget::Simulated => Some("sim://framework:7878".into()),
        };
        if !self.allow_training_mutations {
            let mut preview_args = sub_args.clone();
            if let Some(ref remote) = remote_display {
                // Display `--remote <addr>` right after `queue <subcmd>`
                let insert_at = preview_args.len().min(2);
                preview_args.insert(insert_at, remote.clone());
                preview_args.insert(insert_at, "--remote".into());
            }
            return Ok(json!({
                "ok": false,
                "pending_confirmation": true,
                "vetoed": true,
                "category": "training_mutation",
                "reason": "training_mutation_requires_confirmation",
                "tool": name,
                "summary": summary,
                "cli_program": "engine-agent",
                "cli_args": sub_args,
                "training_remote": remote_display,
                "display_command": format!("engine-agent {}", format_cli_preview(&preview_args)),
                "args": args,
            }));
        }
        if let Some(sim) = &mut self.sim {
            return Ok(apply_sim_training_mutation(sim, name, args));
        }
        let SpacewarsTarget::Live {
            training_remote,
            engine_agent,
            ..
        } = &self.target
        else {
            unreachable!();
        };
        let program = engine_agent.clone();
        let mut full = sub_args;
        if let Some(remote) = training_remote {
            let insert_at = full.len().min(2);
            full.insert(insert_at, remote.clone());
            full.insert(insert_at, "--remote".into());
        }
        Ok(self
            .run_cli_command(&program, &full, deadline, cancel)
            .await)
    }

    fn tool_read_notes(&self) -> Value {
        match fs::read_to_string(&self.notes_path) {
            Ok(content) => json!({
                "ok": true,
                "path": self.notes_path,
                "exists": true,
                "bytes": content.len(),
                "content": content,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({
                "ok": true,
                "path": self.notes_path,
                "exists": false,
                "bytes": 0,
                "content": "",
            }),
            Err(e) => json!({
                "ok": false,
                "error": format!("failed to read notes: {e}"),
            }),
        }
    }

    fn tool_update_notes(&self, args: &Value) -> Value {
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return json!({"ok": false, "error": "missing string field 'content'"});
        };
        if content.len() > MAX_NOTES_BYTES {
            return json!({
                "ok": false,
                "error": format!("notes exceed {MAX_NOTES_BYTES} byte limit"),
            });
        }
        if let Some(parent) = self.notes_path.parent()
            && let Err(e) = fs::create_dir_all(parent)
        {
            return json!({"ok": false, "error": format!("failed to create notes dir: {e}")});
        }
        match write_atomic(&self.notes_path, content.as_bytes()) {
            Ok(()) => json!({
                "ok": true,
                "path": self.notes_path,
                "bytes_written": content.len(),
            }),
            Err(e) => json!({"ok": false, "error": format!("failed to write notes: {e}")}),
        }
    }

    pub async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        if let Some(sim) = self.sim.as_mut() {
            sim.stage_session = None;
        }
        if let Some(proc) = self.in_flight_oneshot.take() {
            let pending = proc.into_pending_cleanup(false);
            self.pending_stage_cleanups.push(pending);
        }
        if let Some(proc) = self.stage_session.take() {
            let pending = proc.into_pending_cleanup(true);
            self.pending_stage_cleanups.push(pending);
        }
        self.drain_pending_stage_cleanups(deadline).await;
        if !self.pending_stage_cleanups.is_empty() {
            return vec![format!(
                "spacewars stage-session supervisor teardown unconfirmed ({} unresolved session(s))",
                self.pending_stage_cleanups.len()
            )];
        }
        Vec::new()
    }
}

pub struct SpacewarsEffects<M> {
    pub inner: M,
    pub workspace: Arc<Mutex<SpacewarsWorkspace>>,
}

#[async_trait::async_trait]
impl<M: Effects> Effects for SpacewarsEffects<M> {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome {
        match &effect.kind {
            EffectKind::StartWorkspace => {
                let mut ws = self.workspace.lock().await;
                match ws.check_ready(deadline, cancel).await {
                    Ok(()) => Outcome::WorkspaceStarted,
                    Err(error) => Outcome::Failed(format!("spacewars setup failed: {error}")),
                }
            }
            EffectKind::Tool(request) => {
                let mut ws = self.workspace.lock().await;
                ws.execute_tool(request, deadline, cancel).await
            }
            EffectKind::Cleanup => Outcome::Cleaned(self.cleanup(deadline).await),
            _ => self.inner.execute(effect, deadline, cancel, chunks).await,
        }
    }

    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        let mut residuals = self.workspace.lock().await.cleanup(deadline).await;
        residuals.extend(self.inner.cleanup(deadline).await);
        residuals
    }
}

fn build_app_mutation_cli(name: &str, args: &Value) -> Result<(Vec<String>, String)> {
    match name {
        "spacewars_ui_activate" => {
            let control_id = args["control_id"]
                .as_str()
                .ok_or("missing control_id")?
                .to_owned();
            let mut cli = vec!["ui".into(), "activate".into(), "--json".into()];
            if let Some(s) = args.get("expect_screen").and_then(Value::as_str) {
                cli.push("--expect-screen".into());
                cli.push(s.into());
            }
            if let Some(r) = args.get("expect_revision").and_then(Value::as_u64) {
                cli.push("--expect-revision".into());
                cli.push(r.to_string());
            }
            cli.push("--".into());
            cli.push(control_id.clone());
            Ok((cli, format!("Activate UI control `{control_id}`")))
        }
        "spacewars_ui_press" => {
            let action = args["action"].as_str().ok_or("missing action")?.to_owned();
            let mut cli = vec!["ui".into(), "press".into(), "--json".into()];
            if let Some(s) = args.get("expect_screen").and_then(Value::as_str) {
                cli.push("--expect-screen".into());
                cli.push(s.into());
            }
            if let Some(r) = args.get("expect_revision").and_then(Value::as_u64) {
                cli.push("--expect-revision".into());
                cli.push(r.to_string());
            }
            cli.push(action.clone());
            Ok((cli, format!("Send menu action `{action}`")))
        }
        "spacewars_clock_trigger" => {
            let event = args["event"].as_str().ok_or("missing event")?.to_owned();
            let mut cli = vec!["clock".into(), "trigger".into(), "--json".into()];
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(e) = args.get("expect_event_id").and_then(Value::as_u64) {
                cli.push("--expect-event-id".into());
                cli.push(e.to_string());
            }
            if let Some(c) = args.get("crow_count").and_then(Value::as_u64) {
                cli.push("--crow-count".into());
                cli.push(c.to_string());
            }
            if args.get("flat_stage").and_then(Value::as_bool) == Some(true) {
                cli.push("--flat-stage".into());
            }
            if let Some(side) = args.get("entry_side").and_then(Value::as_str) {
                cli.push("--entry-side".into());
                cli.push(side.into());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push(event.clone());
            Ok((cli, format!("Trigger Clock event `{event}`")))
        }
        "spacewars_clock_message" => {
            let text = args["text"].as_str().ok_or("missing text")?.to_owned();
            let mut cli = vec!["clock".into(), "message".into(), "--json".into()];
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push("--".into());
            cli.push(text.clone());
            Ok((cli, format!("Set Clock marquee message \"{text}\"")))
        }
        "spacewars_clock_presents" => {
            let action = args["action"].as_str().ok_or("missing action")?.to_owned();
            let mut cli = vec!["clock".into(), "presents".into(), "--json".into()];
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push(action.clone());
            Ok((cli, format!("Clock presents action `{action}`")))
        }
        "spacewars_host_training" => {
            let mut cli = vec!["host".into(), "training".into(), "--json".into()];
            let mut details = Vec::new();
            if let Some(view) = args.get("view").and_then(Value::as_str) {
                cli.push("--view".into());
                cli.push(view.into());
                details.push(format!("view={view}"));
            }
            if let Some(panel) = args.get("panel").and_then(Value::as_str) {
                cli.push("--panel".into());
                cli.push(panel.into());
                details.push(format!("panel={panel}"));
            }
            if let Some(run) = args.get("run").and_then(Value::as_str).map(str::trim)
                && !run.is_empty()
            {
                cli.push("--run".into());
                cli.push(run.into());
                details.push(format!("run={run}"));
            }
            let summary = if details.is_empty() {
                "Open Space Wars Training Viewer".to_owned()
            } else {
                format!("Open Training Viewer ({})", details.join(", "))
            };
            Ok((cli, summary))
        }
        "spacewars_host_launch" => {
            let scenario = args["scenario"]
                .as_str()
                .ok_or("missing scenario")?
                .trim()
                .to_owned();
            let mut cli = vec!["host".into(), "launch".into(), "--json".into()];
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push("--".into());
            cli.push(scenario.clone());
            Ok((cli, format!("Launch scenario `{scenario}`")))
        }
        "spacewars_host_pause" => {
            let mut cli = vec!["host".into(), "pause".into(), "--json".into()];
            if let Some(r) = args.get("expect_revision").and_then(Value::as_u64) {
                cli.push("--expect-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            Ok((cli, "Pause active Space Wars gameplay".into()))
        }
        "spacewars_input_press" => {
            let button = args["button"].as_str().ok_or("missing button")?.to_owned();
            let mut cli = vec!["input".into(), "press".into(), "--json".into()];
            if let Some(p) = args.get("player").and_then(Value::as_u64) {
                cli.push("--player".into());
                cli.push(p.to_string());
            }
            if let Some(p) = args.get("profile").and_then(Value::as_str) {
                cli.push("--profile".into());
                cli.push(p.into());
            }
            if let Some(ms) = args.get("hold_ms").and_then(Value::as_u64) {
                cli.push("--hold-ms".into());
                cli.push(ms.to_string());
            }
            if let Some(s) = args.get("expect_screen").and_then(Value::as_str) {
                cli.push("--expect-screen".into());
                cli.push(s.into());
            }
            if let Some(r) = args.get("expect_revision").and_then(Value::as_u64) {
                cli.push("--expect-revision".into());
                cli.push(r.to_string());
            }
            cli.push("--".into());
            cli.push(button.clone());
            Ok((cli, format!("Press virtual button `{button}`")))
        }
        "spacewars_scene_brain" => {
            let actor = args["actor"]
                .as_str()
                .ok_or("missing actor")?
                .trim()
                .to_owned();
            let brain = args["brain"]
                .as_str()
                .ok_or("missing brain")?
                .trim()
                .to_owned();
            let mut cli = vec!["scene".into(), "brain".into(), "--json".into()];
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push("--".into());
            cli.push(actor.clone());
            cli.push(brain.clone());
            Ok((cli, format!("Swap brain on `{actor}` to `{brain}`")))
        }
        "spacewars_scene_direct" => {
            let actor = args["actor"]
                .as_str()
                .ok_or("missing actor")?
                .trim()
                .to_owned();
            let directive = args["directive"]
                .as_str()
                .ok_or("missing directive")?
                .trim()
                .to_owned();
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut cli = vec!["scene".into(), "direct".into(), "--json".into()];
            if let Some(ttl_ms) = args.get("ttl_ms").and_then(Value::as_u64) {
                cli.push("--ttl".into());
                cli.push(format!("{ttl_ms}ms"));
            }
            if let Some(wf) = args.get("weapons_free").and_then(Value::as_bool) {
                cli.push(if wf {
                    "--weapons-free".into()
                } else {
                    "--weapons-hold".into()
                });
            }
            if let Some(ar) = args.get("arrival_radius").and_then(Value::as_f64) {
                cli.push("--arrival-radius".into());
                cli.push(ar.to_string());
            }
            if let Some(so) = args.get("stand_off").and_then(Value::as_f64) {
                cli.push("--stand-off".into());
                cli.push(so.to_string());
            }
            if let Some(face) = args
                .get("face")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli.push("--face".into());
                cli.push(face.to_owned());
            }
            if let Some(emote) = args.get("emote").and_then(Value::as_str) {
                cli.push("--emote".into());
                cli.push(emote.to_owned());
            }
            if let Some(narrow) = args.get("narrow").and_then(Value::as_f64) {
                cli.push("--narrow".into());
                cli.push(narrow.to_string());
            }
            if let Some(brightness) = args.get("brightness").and_then(Value::as_f64) {
                cli.push("--brightness".into());
                cli.push(brightness.to_string());
            }
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push("--".into());
            cli.push(actor.clone());
            cli.push(directive.clone());
            if let Some(ref tgt) = target {
                cli.push(tgt.clone());
            }
            let summary = match &target {
                Some(tgt) => format!("Direct `{actor}`: {directive}({tgt})"),
                None => format!("Direct `{actor}`: {directive}"),
            };
            Ok((cli, summary))
        }
        "spacewars_scene_say" => {
            let actor = args["actor"]
                .as_str()
                .ok_or("missing actor")?
                .trim()
                .to_owned();
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut cli = vec!["scene".into(), "say".into(), "--json".into()];
            if let Some(ttl_ms) = args.get("ttl_ms").and_then(Value::as_u64) {
                cli.push("--ttl".into());
                cli.push(format!("{ttl_ms}ms"));
            }
            if let Some(style) = args.get("style").and_then(Value::as_str) {
                cli.push("--style".into());
                cli.push(style.to_owned());
            }
            if let Some(voice) = args
                .get("voice")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli.push(format!("--voice={voice}"));
            }
            if let Some(rate) = args.get("rate_wpm").and_then(Value::as_u64) {
                cli.push("--rate-wpm".into());
                cli.push(rate.to_string());
            }
            if args.get("interrupt").and_then(Value::as_bool) == Some(true) {
                cli.push("--interrupt".into());
            }
            if clear {
                cli.push("--clear".into());
            }
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            cli.push("--".into());
            cli.push(actor.clone());
            if !clear && let Some(ref line) = text {
                cli.push(line.clone());
            }
            let summary = if clear {
                format!("Clear speech bubble on `{actor}`")
            } else {
                format!("Speak on `{actor}`: \"{}\"", text.as_deref().unwrap_or(""))
            };
            Ok((cli, summary))
        }
        "spacewars_scene_cue" => {
            let cue = args
                .get("cue")
                .and_then(Value::as_object)
                .ok_or("missing cue object")?;
            let has_beat_key = cue.contains_key("beat");
            let has_beats_key = cue.contains_key("beats");
            if has_beat_key == has_beats_key {
                return Err("cue must specify either `beat` or `beats`, not both".into());
            }
            if has_beat_key && !cue["beat"].is_object() {
                return Err("cue.beat must be a JSON object".into());
            }
            if has_beats_key
                && !cue["beats"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_object))
            {
                return Err("cue.beats must be a non-empty array of beat objects".into());
            }
            let cue_json = serde_json::to_string(cue)?;
            let mut cli = vec![
                "scene".into(),
                "cue".into(),
                "--json".into(),
                "--json-input".into(),
                cue_json,
            ];
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            Ok((cli, summarize_scene_cue(cue)))
        }
        "spacewars_scene_clear" => {
            let actor = args
                .get("actor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut cli = vec!["scene".into(), "clear".into(), "--json".into()];
            if let Some(r) = args.get("expect_scenario_revision").and_then(Value::as_u64) {
                cli.push("--expect-scenario-revision".into());
                cli.push(r.to_string());
            }
            if let Some(t) = args.get("timeout_secs").and_then(Value::as_u64) {
                cli.push("--timeout".into());
                cli.push(format!("{t}s"));
            }
            if let Some(ref a) = actor {
                cli.push("--".into());
                cli.push(a.clone());
            }
            let summary = match &actor {
                Some(a) => format!("Clear director lease on `{a}`"),
                None => "Clear all active director leases".into(),
            };
            Ok((cli, summary))
        }
        other => Err(format!("unknown app mutation tool: {other}").into()),
    }
}

fn build_training_mutation_cli(name: &str, args: &Value) -> Result<(Vec<String>, String)> {
    match name {
        "training_queue_enqueue" => {
            let kind = args["kind"].as_str().ok_or("missing kind")?;
            let target = args["recipe_or_run"]
                .as_str()
                .ok_or("missing recipe_or_run")?
                .trim()
                .to_owned();
            let subcmd = if kind == "resume" {
                "add-resume"
            } else {
                "add-train"
            };
            let mut cli = vec!["queue".into(), subcmd.into()];
            if let Some(n) = args.get("name").and_then(Value::as_str) {
                cli.push("--name".into());
                cli.push(n.into());
            }
            if let Some(g) = args.get("generations").and_then(Value::as_u64) {
                cli.push("--generations".into());
                cli.push(g.to_string());
            }
            if kind == "resume"
                && let Some(ag) = args.get("add_generations").and_then(Value::as_u64)
            {
                cli.push("--add-generations".into());
                cli.push(ag.to_string());
            }
            if kind == "train"
                && let Some(seed) = args.get("seed").and_then(Value::as_u64)
            {
                cli.push("--seed".into());
                cli.push(seed.to_string());
            }
            if let Some(m) = args.get("max_minutes").and_then(Value::as_u64) {
                cli.push("--max-minutes".into());
                cli.push(m.to_string());
            }
            if let Some(s) = args.get("stagnation_limit").and_then(Value::as_u64) {
                cli.push("--stagnation-limit".into());
                cli.push(s.to_string());
            }
            if let Some(t) = args.get("target_tier").and_then(Value::as_u64) {
                cli.push("--target-tier".into());
                cli.push(t.to_string());
            }
            if kind == "train" {
                if let Some(s) = args.get("start_from_run").and_then(Value::as_str) {
                    cli.push("--start-from-run".into());
                    cli.push(s.into());
                }
                if let Some(s) = args.get("start_from_champion").and_then(Value::as_str) {
                    cli.push("--start-from-champion".into());
                    cli.push(s.into());
                }
                if let Some(rom) = args.get("rom").and_then(Value::as_str) {
                    cli.push("--rom".into());
                    cli.push(rom.into());
                }
                if let Some(pop) = args.get("population").and_then(Value::as_u64) {
                    cli.push("--population".into());
                    cli.push(pop.to_string());
                }
                if let Some(isl) = args.get("islands").and_then(Value::as_u64) {
                    cli.push("--islands".into());
                    cli.push(isl.to_string());
                }
                if let Some(mix) = args.get("case_mix").and_then(Value::as_str) {
                    cli.push("--case-mix".into());
                    cli.push(mix.into());
                }
                if let Some(ac) = args.get("auto_curriculum").and_then(Value::as_bool) {
                    cli.push("--auto-curriculum".into());
                    cli.push(if ac { "true".into() } else { "false".into() });
                }
            }
            if args.get("auto_analyze").and_then(Value::as_bool) == Some(true) {
                cli.push("--auto-analyze".into());
            }
            cli.push("--".into());
            cli.push(target.clone());
            let label = match args.get("name").and_then(Value::as_str) {
                Some(n) => format!("Enqueue {kind} `{target}` as `{n}`"),
                None => format!("Enqueue {kind} `{target}`"),
            };
            Ok((cli, label))
        }
        "training_queue_move" => {
            let id = args["id"].as_u64().ok_or("missing id")?;
            let dir = args["direction"].as_str().ok_or("missing direction")?;
            let steps = args.get("steps").and_then(Value::as_u64).unwrap_or(1);
            let cli = vec![
                "queue".into(),
                "move".into(),
                "--steps".into(),
                steps.to_string(),
                id.to_string(),
                dir.into(),
            ];
            Ok((cli, format!("Move training job #{id} {dir} by {steps}")))
        }
        "training_queue_job_control" => {
            let action = args["action"].as_str().ok_or("missing action")?;
            let id = args["id"].as_u64().ok_or("missing id")?;
            let cli = vec!["queue".into(), action.into(), id.to_string()];
            Ok((cli, format!("{action} training job #{id}")))
        }
        "training_queue_flow" => {
            let action = args["action"].as_str().ok_or("missing action")?;
            let (cli, summary) = match action {
                "skip" => (
                    vec!["queue".into(), "skip".into()],
                    "Skip active training job after current generation".into(),
                ),
                "switch-now" => (
                    vec!["queue".into(), "switch-now".into()],
                    "Abort active generation and switch immediately".into(),
                ),
                "cancel-switch" => (
                    vec!["queue".into(), "cancel-switch".into()],
                    "Cancel pending queue reorder switch".into(),
                ),
                "pause-after-on" => (
                    vec!["queue".into(), "pause-after".into(), "on".into()],
                    "Pause training queue after current job finishes".into(),
                ),
                "pause-after-off" => (
                    vec!["queue".into(), "pause-after".into(), "off".into()],
                    "Resume training queue auto-advancement".into(),
                ),
                "prune" => (
                    vec!["queue".into(), "prune".into()],
                    "Prune finished/stopped jobs from queue history".into(),
                ),
                "clear" => (
                    vec!["queue".into(), "clear".into()],
                    "Clear all pending queued training jobs".into(),
                ),
                other => return Err(format!("unknown queue flow action: {other}").into()),
            };
            Ok((cli, summary))
        }
        "training_queue_schedule" => {
            let mut cli = vec!["queue".into(), "schedule".into()];
            let mut parts = Vec::new();
            if let Some(slots) = args.get("slots").and_then(Value::as_u64) {
                cli.push("--slots".into());
                cli.push(slots.to_string());
                parts.push(format!("slots={slots}"));
            }
            if let Some(mins) = args.get("slice_minutes").and_then(Value::as_u64) {
                cli.push("--slice-minutes".into());
                cli.push(mins.to_string());
                parts.push(format!("slice={mins}m"));
            }
            if let Some(secs) = args.get("slice_seconds").and_then(Value::as_u64) {
                cli.push("--slice-seconds".into());
                cli.push(secs.to_string());
                parts.push(format!("slice={secs}s"));
            }
            if let Some(mode) = args.get("mode").and_then(Value::as_str) {
                cli.push("--mode".into());
                cli.push(mode.into());
                parts.push(format!("mode={mode}"));
            }
            Ok((
                cli,
                format!("Update training schedule ({})", parts.join(", ")),
            ))
        }
        other => Err(format!("unknown training mutation tool: {other}").into()),
    }
}

fn summarize_scene_cue(cue: &serde_json::Map<String, Value>) -> String {
    let beats: Vec<&Value> = if let Some(b) = cue.get("beat").filter(|v| v.is_object()) {
        vec![b]
    } else if let Some(arr) = cue.get("beats").and_then(Value::as_array) {
        arr.iter().filter(|v| v.is_object()).collect()
    } else {
        Vec::new()
    };
    let kinds: Vec<&str> = beats
        .iter()
        .take(4)
        .map(|b| b.get("type").and_then(Value::as_str).unwrap_or("beat"))
        .collect();
    let suffix = if beats.len() > 4 { ", …" } else { "" };
    let interrupt = if cue.get("interrupt_speech").and_then(Value::as_bool) == Some(true) {
        " [INTERRUPT SPEECH]"
    } else {
        ""
    };
    if kinds.is_empty() {
        format!("Apply live scene cue (0 beats){interrupt}")
    } else {
        format!(
            "Apply live scene cue ({} beat(s): {}{suffix}){interrupt}",
            beats.len(),
            kinds.join(", ")
        )
    }
}

fn sim_actor_matches(actor_id: &str, pattern: &str) -> bool {
    let p = pattern.trim();
    !p.is_empty() && (actor_id == p || actor_id.strip_prefix(p).is_some_and(|r| r.starts_with(':')))
}

fn sim_eval_predicate(state: &Value, pred: &Value, baseline_tick: u64) -> bool {
    let Some(obj) = pred.as_object() else {
        return false;
    };
    if let Some(rev) = obj.get("scenario_revision").and_then(Value::as_u64)
        && state["scenario_revision"].as_u64() != Some(rev)
    {
        return false;
    }
    if let Some(scen) = obj.get("scenario").and_then(Value::as_str)
        && state["scenario"].as_str() != Some(scen)
    {
        return false;
    }
    let tick = state["tick"].as_u64().unwrap_or(0);
    if let Some(after) = obj.get("tick_after").and_then(Value::as_u64)
        && tick <= after
    {
        return false;
    }
    if let Some(delta) = obj
        .get("tick_delta")
        .or_else(|| obj.get("ticks"))
        .and_then(Value::as_u64)
        && tick < baseline_tick.saturating_add(delta)
    {
        return false;
    }
    let actors = state["actors"].as_array();
    if let Some(absent) = obj.get("actor_absent").and_then(Value::as_str)
        && actors.is_some_and(|list| {
            list.iter().any(|a| {
                a["id"]
                    .as_str()
                    .is_some_and(|id| sim_actor_matches(id, absent))
            })
        })
    {
        return false;
    }
    if let Some(ev) = obj
        .get("event_kind")
        .or_else(|| obj.get("event"))
        .and_then(Value::as_str)
    {
        let matched = state["clock"]["event_kind"].as_str() == Some(ev)
            || state["clock"]["active_visitors"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x.as_str() == Some(ev)));
        if !matched {
            return false;
        }
    }
    if obj.get("event_idle").and_then(Value::as_bool) == Some(true)
        && !(state["clock"]["lifecycle"].as_str() == Some("idle")
            && state["clock"]["event_kind"].is_null())
    {
        return false;
    }
    if obj.get("speech_idle").and_then(Value::as_bool) == Some(true) {
        let has_speech = actors.is_some_and(|list| {
            list.iter()
                .any(|a| a.get("saying").and_then(Value::as_str).is_some())
        });
        if has_speech {
            return false;
        }
    }
    if let Some(owner_spec) = obj.get("planet_owner").and_then(Value::as_str)
        && let Some((pid_s, seat_s)) = owner_spec.split_once(':')
        && let Ok(pid) = pid_s.parse::<u64>()
    {
        let want_seat =
            if seat_s.eq_ignore_ascii_case("neutral") || seat_s.eq_ignore_ascii_case("none") {
                None
            } else {
                seat_s.parse::<u64>().ok()
            };
        let ok = state["spacewars"]["planets"]
            .as_array()
            .is_some_and(|list| {
                list.iter()
                    .any(|p| p["id"].as_u64() == Some(pid) && p["owner"].as_u64() == want_seat)
            });
        if !ok {
            return false;
        }
    }
    if let Some(want_over) = obj.get("match_over").and_then(Value::as_bool)
        && state["spacewars"]["match_over"].as_bool() != Some(want_over)
    {
        return false;
    }

    let actor_pat = obj.get("actor").and_then(Value::as_str);
    let posture = obj.get("posture").and_then(Value::as_str);
    let controller = obj.get("controller").and_then(Value::as_str);
    let human_takeover = obj.get("human_takeover").and_then(Value::as_bool) == Some(true);
    let brain = obj.get("brain").and_then(Value::as_str);
    let lease_id = obj.get("lease_id").and_then(Value::as_u64);
    let lease_status = obj.get("lease_status").and_then(Value::as_str);
    let lease_terminal = obj.get("lease_terminal").and_then(Value::as_bool) == Some(true);

    if actor_pat.is_some()
        || posture.is_some()
        || controller.is_some()
        || human_takeover
        || brain.is_some()
        || lease_id.is_some()
        || lease_status.is_some()
        || lease_terminal
    {
        let live_match = actors.is_some_and(|list| {
            list.iter().any(|a| {
                actor_pat
                    .is_none_or(|p| a["id"].as_str().is_some_and(|id| sim_actor_matches(id, p)))
                    && posture.is_none_or(|p| a["posture"].as_str() == Some(p))
                    && controller.is_none_or(|c| a["controller"].as_str() == Some(c))
                    && (!human_takeover
                        || a["controller"].as_str() == Some("human")
                        || a["lease"]["status"].as_str() == Some("human_override"))
                    && brain.is_none_or(|b| a["brain"].as_str() == Some(b))
                    && lease_id.is_none_or(|id| a["lease"]["lease_id"].as_u64() == Some(id))
                    && lease_status.is_none_or(|st| a["lease"]["status"].as_str() == Some(st))
                    && (!lease_terminal
                        || a["lease"]["status"]
                            .as_str()
                            .is_some_and(|st| st != "active"))
            })
        });
        if !live_match {
            return false;
        }
    }
    true
}

fn simulate_scene_wait(sim: &mut SimSpacewars, args: &Value) -> Value {
    if let Some(expected_rev) = args.get("expect_scenario_revision").and_then(Value::as_u64)
        && sim.scenario_revision != expected_rev
    {
        return json!({
            "ok": false,
            "source": "simulated",
            "error": format!("stale-revision: expected {expected_rev}, current {}", sim.scenario_revision),
        });
    }
    let paused = sim.screen == "pause.main";
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(10);
    let max_ticks = if paused {
        0
    } else {
        timeout_secs.saturating_mul(60)
    };
    let baseline_tick = sim.sim_tick;
    sim.prune_expired_speech();

    let try_advance_for_pred = |sim: &mut SimSpacewars, pred: &Value| -> bool {
        let state = sim.scene_state_json();
        if sim_eval_predicate(&state, pred, baseline_tick) {
            return true;
        }
        if paused {
            return false;
        }
        // Compute required tick progression within timeout budget.
        let mut needed: u64 = 0;
        if let Some(delta) = pred
            .get("tick_delta")
            .or_else(|| pred.get("ticks"))
            .and_then(Value::as_u64)
        {
            needed = needed.max(delta);
        }
        if let Some(after) = pred.get("tick_after").and_then(Value::as_u64)
            && after >= baseline_tick
        {
            needed = needed.max(after.saturating_sub(baseline_tick).saturating_add(1));
        }
        if pred.get("speech_idle").and_then(Value::as_bool) == Some(true)
            && let Some(max_exp) = sim.speech.values().map(|(_, exp)| *exp).max()
            && max_exp > baseline_tick
        {
            needed = needed.max(max_exp.saturating_sub(baseline_tick));
        }
        if needed > max_ticks {
            return false;
        }
        let prev_tick = sim.sim_tick;
        let prev_leases = sim.leases.clone();
        if needed > 0 {
            sim.sim_tick = baseline_tick.saturating_add(needed);
            sim.prune_expired_speech();
        }
        // Simulate active lease arrival on explicit lease_status/lease_terminal waits.
        if let Some(target_status) = pred.get("lease_status").and_then(Value::as_str) {
            let target_actor = pred.get("actor").and_then(Value::as_str);
            let target_id = pred.get("lease_id").and_then(Value::as_u64);
            for (id, lease) in &mut sim.leases {
                if target_actor.is_none_or(|p| sim_actor_matches(id, p))
                    && target_id.is_none_or(|want| lease.lease_id == want)
                {
                    lease.status = target_status.to_owned();
                }
            }
        }
        if pred.get("lease_terminal").and_then(Value::as_bool) == Some(true)
            && let Some(target_id) = pred.get("lease_id").and_then(Value::as_u64)
        {
            let target_actor = pred.get("actor").and_then(Value::as_str);
            for (id, lease) in &mut sim.leases {
                if lease.lease_id == target_id
                    && lease.status == "active"
                    && target_actor.is_none_or(|p| sim_actor_matches(id, p))
                {
                    lease.status = "arrived".into();
                }
            }
        }
        if pred.get("event_idle").and_then(Value::as_bool) == Some(true)
            && pred.get("actor_absent").is_none()
            && pred.get("actor").is_none()
        {
            sim.clock_lifecycle = "idle".into();
            sim.clock_event = None;
            sim.clock_phase = None;
            sim.duck_present = false;
            sim.crow_count = 0;
        }
        let next_state = sim.scene_state_json();
        if sim_eval_predicate(&next_state, pred, baseline_tick) {
            true
        } else {
            sim.sim_tick = prev_tick;
            sim.leases = prev_leases;
            false
        }
    };

    if let Some(any_val) = args.get("any").and_then(Value::as_array) {
        let initial_state = sim.scene_state_json();
        for (idx, pred) in any_val.iter().enumerate() {
            if sim_eval_predicate(&initial_state, pred, baseline_tick) {
                return json!({
                    "ok": true,
                    "source": "simulated",
                    "authoritative": false,
                    "data": {
                        "schema_version": 1,
                        "matched_index": idx,
                        "matched_name": pred.get("name").and_then(Value::as_str),
                        "matched_description": format!("simulated condition #{idx}"),
                        "elapsed_ms": 0,
                        "state": initial_state,
                    },
                });
            }
        }
        for (idx, pred) in any_val.iter().enumerate() {
            if try_advance_for_pred(sim, pred) {
                let elapsed_ms = sim.sim_tick.saturating_sub(baseline_tick) * 1000 / 60;
                return json!({
                    "ok": true,
                    "source": "simulated",
                    "authoritative": false,
                    "data": {
                        "schema_version": 1,
                        "matched_index": idx,
                        "matched_name": pred.get("name").and_then(Value::as_str),
                        "matched_description": format!("simulated condition #{idx}"),
                        "elapsed_ms": elapsed_ms,
                        "state": sim.scene_state_json(),
                    },
                });
            }
        }
        return json!({
            "ok": false,
            "source": "simulated",
            "authoritative": false,
            "timed_out": true,
            "error": if paused {
                "simulated scene is paused; no wait condition matched"
            } else {
                "timed out waiting for any simulated scene condition to match"
            },
            "data": sim.scene_state_json(),
        });
    }

    if try_advance_for_pred(sim, args) {
        json!({
            "ok": true,
            "source": "simulated",
            "matched": true,
            "data": sim.scene_state_json(),
        })
    } else {
        json!({
            "ok": false,
            "source": "simulated",
            "matched": false,
            "timed_out": true,
            "error": if paused {
                "simulated scene is paused; wait condition did not match"
            } else {
                "timed out waiting for simulated scene condition to match"
            },
            "data": sim.scene_state_json(),
        })
    }
}

fn expand_sim_cue_beats<'a>(beats: &'a [Value], out: &mut Vec<&'a Value>) {
    for beat in beats {
        if beat.get("type").and_then(Value::as_str) == Some("parallel")
            && let Some(inner) = beat.get("beats").and_then(Value::as_array)
        {
            expand_sim_cue_beats(inner, out);
        } else {
            out.push(beat);
        }
    }
}

fn apply_sim_scene_cue(sim: &mut SimSpacewars, args: &Value) -> Value {
    let Some(cue) = args.get("cue").and_then(Value::as_object) else {
        return json!({
            "ok": false,
            "source": "simulated",
            "error": "missing cue object",
        });
    };
    let mut flat_beats = Vec::new();
    if let Some(single) = cue.get("beat").filter(|v| v.is_object()) {
        expand_sim_cue_beats(std::slice::from_ref(single), &mut flat_beats);
    } else if let Some(list) = cue.get("beats").and_then(Value::as_array) {
        expand_sim_cue_beats(list, &mut flat_beats);
    }
    if cue.get("interrupt_speech").and_then(Value::as_bool) == Some(true) {
        sim.speech.clear();
    }
    let mut leases = serde_json::Map::new();
    let mut unsimulated_beats = Vec::new();
    for beat in &flat_beats {
        let kind = beat.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "trigger" => {
                let res = apply_sim_app_mutation(sim, "spacewars_clock_trigger", beat);
                if res["ok"] != true {
                    return res;
                }
            }
            "brain" => {
                let res = apply_sim_app_mutation(sim, "spacewars_scene_brain", beat);
                if res["ok"] != true {
                    return res;
                }
            }
            "direct" => {
                let mut direct_args = serde_json::Map::new();
                if let Some(a) = beat.get("actor") {
                    direct_args.insert("actor".into(), a.clone());
                }
                if let Some(goal) = beat.get("goal").and_then(Value::as_object) {
                    for (k, v) in goal {
                        direct_args.insert(k.clone(), v.clone());
                    }
                } else {
                    for k in ["directive", "target", "ttl_ms"] {
                        if let Some(v) = beat.get(k) {
                            direct_args.insert(k.into(), v.clone());
                        }
                    }
                }
                let res = apply_sim_app_mutation(
                    sim,
                    "spacewars_scene_direct",
                    &Value::Object(direct_args),
                );
                if res["ok"] != true {
                    return res;
                }
                if let Some(alias) = beat.get("save_lease_as").and_then(Value::as_str)
                    && let Some(lease_id) = res["data"]["lease"]["lease_id"].as_u64()
                    && let Some(actor) = res["data"]["actor"].as_str()
                {
                    leases.insert(
                        alias.to_owned(),
                        json!({"actor": actor, "lease_id": lease_id}),
                    );
                }
            }
            "say" => {
                let res = apply_sim_app_mutation(sim, "spacewars_scene_say", beat);
                if res["ok"] != true {
                    return res;
                }
            }
            "clear" => {
                let res = apply_sim_app_mutation(sim, "spacewars_scene_clear", beat);
                if res["ok"] != true {
                    return res;
                }
            }
            "camera" | "sfx" | "caption" => {
                unsimulated_beats.push(kind.to_owned());
            }
            other => {
                return json!({
                    "ok": false,
                    "source": "simulated",
                    "error": format!("unsupported beat type in simulated scene cue: {other:?}"),
                });
            }
        }
    }
    let mut data = json!({
        "schema_version": 1,
        "applied_beats": flat_beats.len(),
        "leases": leases,
        "state": sim.scene_state_json(),
    });
    if !unsimulated_beats.is_empty() {
        data["unsimulated_beats"] = json!(unsimulated_beats);
    }
    json!({
        "ok": true,
        "source": "simulated",
        "authoritative": false,
        "data": data,
    })
}

fn apply_sim_app_mutation(sim: &mut SimSpacewars, name: &str, args: &Value) -> Value {
    match name {
        "spacewars_ui_activate" => {
            let id = args["control_id"].as_str().unwrap_or("");
            sim.ui_revision += 1;
            if id == "pause.resume" {
                sim.screen = "gameplay".into();
            } else if id == "pause.exit" {
                sim.screen = "launcher.main".into();
            } else if id == "launcher.training" {
                sim.screen = "launcher.training".into();
            }
            json!({"ok": true, "source": "simulated", "activated": id, "state": sim.ui_state_json()})
        }
        "spacewars_ui_press" => {
            let action = args["action"].as_str().unwrap_or("");
            sim.ui_revision += 1;
            if action == "back" && sim.screen == "pause.main" {
                sim.screen = "gameplay".into();
            }
            json!({"ok": true, "source": "simulated", "action": action, "state": sim.ui_state_json()})
        }
        "spacewars_clock_trigger" => {
            let event = args["event"].as_str().unwrap_or("duck").to_owned();
            sim.clock_event_id += 1;
            sim.clock_lifecycle = "active".into();
            sim.clock_event = Some(event.clone());
            sim.clock_phase = Some("entering".into());
            if event == "duck" {
                sim.duck_present = true;
            } else if event == "crow" {
                let count = args
                    .get("crow_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 4) as usize;
                sim.crow_count = count;
            }
            json!({"ok": true, "source": "simulated", "triggered": event, "state": sim.clock_state_json()})
        }
        "spacewars_clock_message" => {
            let text = args["text"].as_str().unwrap_or("").to_ascii_uppercase();
            sim.clock_message = text.clone();
            json!({"ok": true, "source": "simulated", "saved_message": text, "state": sim.clock_state_json()})
        }
        "spacewars_clock_presents" => {
            let action = args["action"].as_str().unwrap_or("seed").to_owned();
            sim.presents_state = action.clone();
            json!({"ok": true, "source": "simulated", "presents_action": action, "state": sim.clock_state_json()})
        }
        "spacewars_host_training" => {
            sim.ui_revision += 1;
            sim.screen = "launcher.training".into();
            let view = args.get("view").and_then(Value::as_str).unwrap_or("split");
            let panel = args
                .get("panel")
                .and_then(Value::as_str)
                .unwrap_or("replay");
            let run = args.get("run").and_then(Value::as_str).unwrap_or("live");
            json!({
                "ok": true,
                "source": "simulated",
                "view": view,
                "panel": panel,
                "run": run,
                "state": sim.ui_state_json(),
            })
        }
        "spacewars_host_launch" => {
            let scenario = args["scenario"]
                .as_str()
                .unwrap_or("clock")
                .trim()
                .to_owned();
            sim.ui_revision += 1;
            sim.screen = "gameplay".into();
            sim.scenario = scenario.clone();
            json!({"ok": true, "source": "simulated", "launched": scenario, "state": sim.ui_state_json()})
        }
        "spacewars_host_pause" => {
            sim.ui_revision += 1;
            sim.screen = "pause.main".into();
            json!({"ok": true, "source": "simulated", "paused": true, "state": sim.ui_state_json()})
        }
        "spacewars_input_press" => {
            let button = args["button"].as_str().unwrap_or("a");
            json!({"ok": true, "source": "simulated", "pressed": button, "screen": sim.screen})
        }
        "spacewars_scene_brain" => {
            let actor = args["actor"].as_str().unwrap_or("").trim().to_owned();
            let spec = args["brain"].as_str().unwrap_or("").trim().to_owned();
            let (controller, brain) = if spec.eq_ignore_ascii_case("human") {
                ("human".to_owned(), None)
            } else if spec.eq_ignore_ascii_case("scripted") || spec.eq_ignore_ascii_case("off") {
                ("scripted".to_owned(), Some("scripted".to_owned()))
            } else {
                ("c3".to_owned(), Some(spec.clone()))
            };
            sim.brains
                .insert(actor.clone(), (controller.clone(), brain.clone()));
            json!({
                "ok": true,
                "source": "simulated",
                "data": {
                    "schema_version": 1,
                    "actor": actor,
                    "controller": controller,
                    "brain": brain,
                    "note": "applied live in simulated scene",
                    "state": sim.scene_state_json(),
                }
            })
        }
        "spacewars_scene_direct" => {
            let actor = args["actor"].as_str().unwrap_or("").trim().to_owned();
            let directive = args["directive"]
                .as_str()
                .unwrap_or("hold")
                .trim()
                .to_owned();
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| match directive.as_str() {
                    "land_on" => "nearest_unowned".into(),
                    "exit" => "exit(right)".into(),
                    _ => "self".into(),
                });
            let ttl_ms = args
                .get("ttl_ms")
                .and_then(Value::as_u64)
                .unwrap_or(5_000)
                .clamp(100, 300_000) as u32;
            sim.next_lease_id += 1;
            let lease_id = sim.next_lease_id;
            if directive == "exit_ship" {
                sim.ship_on_foot = true;
            } else if directive == "board_ship" {
                sim.ship_on_foot = false;
            }
            let status = if matches!(directive.as_str(), "exit_ship" | "board_ship") {
                "arrived"
            } else {
                "active"
            };
            sim.leases.insert(
                actor.clone(),
                SimLease {
                    lease_id,
                    directive: directive.clone(),
                    target: target.clone(),
                    status: status.into(),
                    remaining_ms: ttl_ms,
                },
            );
            json!({
                "ok": true,
                "source": "simulated",
                "data": {
                    "schema_version": 1,
                    "actor": actor,
                    "lease": {
                        "lease_id": lease_id,
                        "directive": directive,
                        "target": target,
                        "status": status,
                        "remaining_ms": ttl_ms,
                    },
                    "state": sim.scene_state_json(),
                }
            })
        }
        "spacewars_scene_say" => {
            let actor = args["actor"].as_str().unwrap_or("").trim().to_owned();
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let style = args
                .get("style")
                .and_then(Value::as_str)
                .unwrap_or("speech");
            let ttl_ms = args
                .get("ttl_ms")
                .and_then(Value::as_u64)
                .unwrap_or(4_000)
                .clamp(300, 30_000) as u32;
            sim.prune_expired_speech();
            let text = if clear {
                sim.speech.remove(&actor);
                None
            } else {
                let line = args
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if line.is_some() && !sim.has_actor(&actor) {
                    return json!({
                        "ok": false,
                        "source": "simulated",
                        "error": format!("actor {actor:?} is not currently present in scene"),
                    });
                }
                if let Some(ref spoken) = line {
                    let ttl_ticks = (u64::from(ttl_ms) * 60).div_ceil(1_000).max(1);
                    let expires = sim.sim_tick.saturating_add(ttl_ticks);
                    sim.speech.insert(actor.clone(), (spoken.clone(), expires));
                } else {
                    sim.speech.remove(&actor);
                }
                line
            };
            json!({
                "ok": true,
                "source": "simulated",
                "data": {
                    "schema_version": 1,
                    "actor": actor,
                    "text": text,
                    "style": style,
                    "ttl_ms": ttl_ms,
                    "voiced": args.get("voice").and_then(Value::as_str).is_some() && !clear,
                    "state": sim.scene_state_json(),
                }
            })
        }
        "spacewars_scene_cue" => apply_sim_scene_cue(sim, args),
        "spacewars_scene_clear" => {
            let actor = args
                .get("actor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut cleared = Vec::new();
            match actor {
                Some(id) => {
                    if sim.leases.remove(id).is_some() {
                        cleared.push(id.to_owned());
                    }
                    sim.speech.remove(id);
                    let prefix = format!("{id}:");
                    let children: Vec<String> = sim
                        .leases
                        .keys()
                        .filter(|k| k.starts_with(&prefix))
                        .cloned()
                        .collect();
                    for child in children {
                        sim.leases.remove(&child);
                        sim.speech.remove(&child);
                        cleared.push(child);
                    }
                    let speech_children: Vec<String> = sim
                        .speech
                        .keys()
                        .filter(|k| k.starts_with(&prefix))
                        .cloned()
                        .collect();
                    for child in speech_children {
                        sim.speech.remove(&child);
                    }
                }
                None => {
                    cleared.extend(sim.leases.keys().cloned());
                    sim.leases.clear();
                    sim.speech.clear();
                }
            }
            json!({
                "ok": true,
                "source": "simulated",
                "data": {
                    "schema_version": 1,
                    "cleared": cleared,
                    "state": sim.scene_state_json(),
                }
            })
        }
        _ => json!({"ok": false, "error": "unsupported simulated app mutation"}),
    }
}

fn apply_sim_training_mutation(sim: &mut SimSpacewars, name: &str, args: &Value) -> Value {
    match name {
        "training_queue_enqueue" => {
            let target = args["recipe_or_run"]
                .as_str()
                .unwrap_or("duck-clock")
                .to_owned();
            let id = sim.next_job_id;
            sim.next_job_id += 1;
            let job_name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{target}-{id}"));
            let gens = args
                .get("generations")
                .or_else(|| args.get("add_generations"))
                .and_then(Value::as_u64)
                .unwrap_or(2000);
            sim.jobs.push(SimJob {
                id,
                name: job_name.clone(),
                recipe: target,
                status: "queued".into(),
                generations_done: 0,
                generations_target: gens,
            });
            json!({"ok": true, "source": "simulated", "enqueued_id": id, "name": job_name, "queue": sim.queue_list_json()})
        }
        "training_queue_move" => {
            let id = args["id"].as_u64().unwrap_or(0);
            let dir = args["direction"].as_str().unwrap_or("up");
            let steps = args.get("steps").and_then(Value::as_u64).unwrap_or(1) as usize;
            if let Some(pos) = sim.jobs.iter().position(|j| j.id == id) {
                let job = sim.jobs.remove(pos);
                let new_pos = if dir == "up" {
                    pos.saturating_sub(steps)
                } else {
                    (pos + steps).min(sim.jobs.len())
                };
                sim.jobs.insert(new_pos, job);
                json!({"ok": true, "source": "simulated", "moved_id": id, "new_index": new_pos, "queue": sim.queue_list_json()})
            } else {
                json!({"ok": false, "source": "simulated", "error": format!("job #{id} not found")})
            }
        }
        "training_queue_job_control" => {
            let action = args["action"].as_str().unwrap_or("");
            let id = args["id"].as_u64().unwrap_or(0);
            match action {
                "remove" => {
                    let before = sim.jobs.len();
                    sim.jobs.retain(|j| j.id != id);
                    if sim.jobs.len() < before {
                        json!({"ok": true, "source": "simulated", "removed_id": id, "queue": sim.queue_list_json()})
                    } else {
                        json!({"ok": false, "source": "simulated", "error": format!("job #{id} not found")})
                    }
                }
                "pause" | "resume" => {
                    if let Some(job) = sim.jobs.iter_mut().find(|j| j.id == id) {
                        job.status = if action == "pause" {
                            "paused".into()
                        } else {
                            "queued".into()
                        };
                        json!({"ok": true, "source": "simulated", "id": id, "status": job.status, "queue": sim.queue_list_json()})
                    } else {
                        json!({"ok": false, "source": "simulated", "error": format!("job #{id} not found")})
                    }
                }
                _ => json!({"ok": false, "error": "invalid action"}),
            }
        }
        "training_queue_flow" => {
            let action = args["action"].as_str().unwrap_or("");
            match action {
                "pause-after-on" => sim.pause_after = true,
                "pause-after-off" => sim.pause_after = false,
                "clear" => sim.jobs.retain(|j| j.status == "running"),
                "prune" => sim
                    .jobs
                    .retain(|j| matches!(j.status.as_str(), "running" | "queued" | "paused")),
                "skip" => {
                    if let Some(j) = sim.jobs.iter_mut().find(|j| j.status == "running") {
                        j.status = "skipped".into();
                    }
                }
                _ => {}
            }
            json!({"ok": true, "source": "simulated", "action": action, "queue": sim.queue_list_json()})
        }
        "training_queue_schedule" => {
            if let Some(slots) = args.get("slots").and_then(Value::as_u64) {
                sim.slots = slots;
            }
            if let Some(mins) = args.get("slice_minutes").and_then(Value::as_u64) {
                sim.slice_seconds = mins * 60;
            }
            if let Some(secs) = args.get("slice_seconds").and_then(Value::as_u64) {
                sim.slice_seconds = secs;
            }
            if let Some(mode) = args.get("mode").and_then(Value::as_str) {
                sim.schedule_mode = mode.into();
            }
            json!({"ok": true, "source": "simulated", "queue": sim.queue_list_json()})
        }
        _ => json!({"ok": false, "error": "unsupported simulated training mutation"}),
    }
}

struct TempScriptGuard {
    path: PathBuf,
    cleaned: bool,
}

impl TempScriptGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleaned: false,
        }
    }

    fn cleanup_now(&mut self) -> std::result::Result<(), String> {
        if self.cleaned {
            return Ok(());
        }
        self.cleaned = true;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "failed removing temp script {}: {e}",
                self.path.display()
            )),
        }
    }
}

impl Drop for TempScriptGuard {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = fs::remove_file(&self.path);
            self.cleaned = true;
        }
    }
}

/// Creates a private (`0600` on Unix) exclusive temp script file, installs the
/// cleanup guard immediately after file creation, writes `bytes`, and removes
/// the file cleanly if writing fails mid-stream.
fn write_private_temp_script(path: &Path, bytes: &[u8]) -> Result<TempScriptGuard> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path).map_err(|e| {
        format!(
            "failed creating temp stage-play script {}: {e}",
            path.display()
        )
    })?;
    let mut guard = TempScriptGuard::new(path.to_path_buf());
    if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let cleanup_suffix = match guard.cleanup_now() {
            Ok(()) => String::new(),
            Err(cleanup_err) => format!(" (cleanup also failed: {cleanup_err})"),
        };
        return Err(format!(
            "failed writing temp stage-play script {}: {e}{cleanup_suffix}",
            path.display()
        )
        .into());
    }
    drop(file);
    Ok(guard)
}

/// Non-Linux fallback for terminating a process group on cancellation/timeout.
/// On Linux, ALL Space Wars subprocesses run through `playtime-stage-supervisor`.
#[cfg(not(target_os = "linux"))]
async fn terminate_process_group(
    child: &mut tokio::process::Child,
    #[cfg(unix)] pgid: Option<rustix::process::Pid>,
) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Signal, kill_process_group};
        if let Some(pgid) = pgid {
            let _ = kill_process_group(pgid, Signal::TERM);
            match tokio::time::timeout(Duration::from_millis(200), child.wait()).await {
                Ok(Ok(_)) => return false,
                Ok(Err(_)) => return true,
                Err(_) => {}
            }
            let _ = kill_process_group(pgid, Signal::KILL);
        } else {
            let _ = child.kill().await;
        }
        !matches!(
            tokio::time::timeout(Duration::from_millis(200), child.wait()).await,
            Ok(Ok(_))
        )
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill().await;
        !matches!(
            tokio::time::timeout(Duration::from_millis(200), child.wait()).await,
            Ok(Ok(_))
        )
    }
}

fn stage_session_playtime_constraints() -> Value {
    json!({
        "disallowed_fields": [
            "request_id",
            "start.snapshot_dir",
            "finish.output",
            "finish.film_dir",
            "finish.save_script",
            "finish.overwrite"
        ],
        "empty_ops_disallow_extra_fields": ["close", "state", "snapshot"],
        "lifecycle": "Playtime manages request_id correlation and snapshot storage privately, writes MP4 exports into --spacewars-film-dir / SPACEWARS_FILM_DIR, and automatically closes any open session at chat-turn cleanup."
    })
}

fn annotate_stage_schema_or_capability(out: &mut Value) {
    if out.get("ok").and_then(Value::as_bool) == Some(true) {
        if let Some(data) = out.get_mut("data").and_then(Value::as_object_mut) {
            data.insert(
                "playtime_constraints".into(),
                stage_session_playtime_constraints(),
            );
        }
    } else if let Some(err) = out.get("error").and_then(Value::as_str)
        && (err.contains("--stage-session-schema") || err.contains("--stage-session"))
    {
        let hint = format!(
            "{err} (hint: installed engine-client appears too old for interactive stage sessions; rebuild/install a Space Wars build supporting `--stage-session` or pass --engine-client)"
        );
        if let Some(obj) = out.as_object_mut() {
            obj.insert("error".into(), json!(hint));
        }
    }
}

fn decode_validated_png_dimensions(bytes: &[u8]) -> std::result::Result<(u32, u32), String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("captured stage snapshot is not a valid PNG image: {e}"))?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return Err("captured stage snapshot has zero dimensions".into());
    }
    Ok((w, h))
}

/// Exact canonical encoded byte size that `playtime-engine` measures for a
/// `spacewars_stage_session` tool message (ASCII-escaped JSON + `"tool_name"`).
fn encoded_stage_tool_message_bytes(resp: &Value) -> usize {
    playtime_engine::tool_message_encoded_size("spacewars_stage_session", resp) as usize
}

/// Keeps ALL stage-session responses (including bulky `state` payloads and
/// noisy error / `export_outcome: "uncertain"` failures) within the controller's
/// encoded tool-message allowance so the generic truncation fallback never
/// strips `ok`, `op`, `sim_tick`, `film_result`, `export_outcome`,
/// `cleanup_uncertain`, or `snapshot_image` (N1/N4).
fn compact_stage_session_response(resp: &mut Value) {
    let is_error_or_uncertain = resp.get("ok").and_then(Value::as_bool) == Some(false)
        || resp.get("export_outcome").is_some()
        || resp.get("cleanup_uncertain").and_then(Value::as_bool) == Some(true);
    let max_encoded = if is_error_or_uncertain {
        960
    } else {
        STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES
    };
    compact_stage_session_response_to_limit(resp, max_encoded);
}

fn truncate_stage_str(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &text[..idx]),
        None => text.to_owned(),
    }
}

fn round_json_f64_1(val: &Value) -> Option<Value> {
    let n = val.as_f64().filter(|v| v.is_finite())?;
    let rounded = (n * 10.0).round() / 10.0;
    rounded.is_finite().then(|| json!(rounded))
}

fn round_json_f64_exact_len_1(val: &Value, expected_len: usize) -> Option<Value> {
    let arr = val.as_array()?;
    if arr.len() != expected_len {
        return None;
    }
    let mut out = Vec::with_capacity(expected_len);
    for item in arr {
        out.push(round_json_f64_1(item)?);
    }
    Some(Value::Array(out))
}

/// Director-friendly compact `scene` summary preserving validated actor IDs,
/// rounded coordinates, postures, active leases, and Clock stage bounds/perches.
fn compact_stage_scene_director_summary(scene: &serde_json::Map<String, Value>) -> Value {
    let mut slim = serde_json::Map::new();
    for key in ["scenario", "phase", "lifecycle", "event"] {
        if let Some(s) = scene.get(key).and_then(Value::as_str) {
            slim.insert(key.into(), json!(truncate_stage_str(s, 48)));
        }
    }
    if let Some(tick) = scene.get("tick").and_then(Value::as_u64) {
        slim.insert("tick".into(), json!(tick));
    }
    if let Some(clock) = scene.get("clock").and_then(Value::as_object) {
        let mut c = serde_json::Map::new();
        for key in ["time_label", "lifecycle", "duck_exit_side"] {
            if let Some(s) = clock.get(key).and_then(Value::as_str) {
                c.insert(key.into(), json!(truncate_stage_str(s, 32)));
            }
        }
        if let Some(visitors) = clock.get("active_visitors").and_then(Value::as_array) {
            let valid_visitors: Vec<Value> = visitors
                .iter()
                .take(8)
                .filter_map(|v| v.as_str().map(|s| json!(truncate_stage_str(s, 32))))
                .collect();
            if !valid_visitors.is_empty() {
                c.insert("active_visitors".into(), Value::Array(valid_visitors));
            }
        }
        if let Some(bounds) = clock
            .get("arena_bounds")
            .and_then(|v| round_json_f64_exact_len_1(v, 4))
        {
            c.insert("arena_bounds".into(), bounds);
        }
        if let Some(floor_y) = clock.get("floor_y").and_then(round_json_f64_1) {
            c.insert("floor_y".into(), floor_y);
        }
        // Validate every perch slot up to 4 without filtering/shifting indices.
        if let Some(perches) = clock.get("digit_perches").and_then(Value::as_array)
            && !perches.is_empty()
            && perches.len() <= 4
        {
            let compact_perches: Option<Vec<Value>> = perches
                .iter()
                .map(|p| round_json_f64_exact_len_1(p, 2))
                .collect();
            if let Some(valid_perches) = compact_perches {
                c.insert("digit_perches".into(), Value::Array(valid_perches));
            }
        }
        if !c.is_empty() {
            slim.insert("clock".into(), Value::Object(c));
        }
    }
    if let Some(actors) = scene.get("actors").and_then(Value::as_array) {
        let prior_omitted = scene
            .get("actors_omitted")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let keep = actors.len().min(16);
        let mut compact_actors = Vec::with_capacity(keep);
        for actor in actors.iter().take(keep) {
            if let Some(aobj) = actor.as_object() {
                let mut item = serde_json::Map::new();
                for key in ["id", "posture", "facing", "brain", "detail"] {
                    if let Some(s) = aobj.get(key).and_then(Value::as_str) {
                        item.insert(key.into(), json!(truncate_stage_str(s, 48)));
                    }
                }
                if let Some(pos) = aobj
                    .get("pos")
                    .and_then(|v| round_json_f64_exact_len_1(v, 2))
                {
                    item.insert("pos".into(), pos);
                }
                if let Some(lease) = aobj.get("lease").and_then(Value::as_object) {
                    let mut l = serde_json::Map::new();
                    for key in ["lease_id", "remaining_ms"] {
                        if let Some(n) = lease.get(key).and_then(Value::as_u64) {
                            l.insert(key.into(), json!(n));
                        }
                    }
                    for key in ["directive", "target", "status"] {
                        if let Some(s) = lease.get(key).and_then(Value::as_str) {
                            l.insert(key.into(), json!(truncate_stage_str(s, 48)));
                        }
                    }
                    if !l.is_empty() {
                        item.insert("lease".into(), Value::Object(l));
                    }
                }
                compact_actors.push(Value::Object(item));
            }
        }
        let total = (actors.len() as u64).saturating_add(prior_omitted);
        let omitted = total.saturating_sub(compact_actors.len() as u64);
        slim.insert("actors".into(), Value::Array(compact_actors));
        if omitted > 0 {
            slim.insert("actors_omitted".into(), json!(omitted));
        }
    } else if let Some(n) = scene.get("actor_count").and_then(Value::as_u64) {
        slim.insert("actor_count".into(), json!(n));
    }
    slim.insert("compacted".into(), json!(true));
    Value::Object(slim)
}

fn compact_stage_scene_minimal_stub(scene: &serde_json::Map<String, Value>) -> Value {
    let mut slim = serde_json::Map::new();
    for key in ["scenario", "phase", "lifecycle", "event"] {
        if let Some(s) = scene.get(key).and_then(Value::as_str) {
            slim.insert(key.into(), json!(truncate_stage_str(s, 48)));
        }
    }
    if let Some(tick) = scene.get("tick").and_then(Value::as_u64) {
        slim.insert("tick".into(), json!(tick));
    }
    if let Some(actors) = scene.get("actors").and_then(Value::as_array) {
        let omitted = scene
            .get("actors_omitted")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total = (actors.len() as u64).saturating_add(omitted);
        slim.insert("actor_count".into(), json!(total));
    } else if let Some(n) = scene.get("actor_count").and_then(Value::as_u64) {
        slim.insert("actor_count".into(), json!(n));
    }
    slim.insert("compacted".into(), json!(true));
    Value::Object(slim)
}

fn compact_stage_session_response_to_limit(resp: &mut Value, max_encoded: usize) {
    let over_budget = |v: &Value| encoded_stage_tool_message_bytes(v) > max_encoded;
    if !over_budget(resp) {
        return;
    }
    let trim_history = |resp: &mut Value, keep: usize| {
        if let Some(obj) = resp.as_object_mut() {
            let extra = if let Some(Value::Array(history)) = obj.get_mut("history")
                && history.len() > keep
            {
                let extra = history.len() - keep;
                history.drain(..extra);
                extra
            } else {
                0
            };
            if extra > 0 {
                let prev = obj
                    .get("history_omitted")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                obj.insert(
                    "history_omitted".into(),
                    json!(prev.saturating_add(extra as u64)),
                );
            }
        }
    };
    let trim_completed_leases = |resp: &mut Value, keep: usize| {
        if let Some(scene) = resp.get_mut("scene").and_then(Value::as_object_mut) {
            let extra = if let Some(Value::Array(leases)) = scene.get_mut("completed_leases")
                && leases.len() > keep
            {
                let extra = leases.len() - keep;
                leases.drain(..extra);
                extra
            } else {
                0
            };
            if extra > 0 {
                let prev = scene
                    .get("completed_leases_omitted")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                scene.insert(
                    "completed_leases_omitted".into(),
                    json!(prev.saturating_add(extra as u64)),
                );
            }
        }
    };
    let trim_bookmarks = |resp: &mut Value, keep: usize| {
        if let Some(obj) = resp.as_object_mut() {
            let total_now = obj
                .get("bookmarks")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let extra = if let Some(Value::Array(bms)) = obj.get_mut("bookmarks")
                && bms.len() > keep
            {
                let extra = bms.len() - keep;
                bms.drain(..extra);
                extra
            } else {
                0
            };
            if extra > 0 {
                let prev = obj
                    .get("bookmarks_omitted")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let new_omitted = prev.saturating_add(extra as u64);
                obj.insert("bookmarks_omitted".into(), json!(new_omitted));
                obj.entry("bookmarks_total".to_owned())
                    .or_insert_with(|| json!(total_now));
            }
        }
    };
    let truncate_str_field = |resp: &mut Value, key: &str, max_bytes: usize| {
        if let Some(obj) = resp.as_object_mut()
            && let Some(text) = obj.get(key).and_then(Value::as_str)
            && text.len() > max_bytes
        {
            let mut end = max_bytes;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            let trimmed = format!("{}...[truncated {} B]", &text[..end], text.len() - end);
            obj.insert(key.into(), json!(trimmed));
        }
    };

    // Trim verbose diagnostics early so stderr never crowds out core metadata.
    truncate_str_field(resp, "stderr", 160);
    if !over_budget(resp) {
        return;
    }
    trim_history(resp, STAGE_HISTORY_TAIL_KEEP);
    if !over_budget(resp) {
        return;
    }
    trim_completed_leases(resp, STAGE_COMPLETED_LEASES_KEEP);
    if !over_budget(resp) {
        return;
    }
    trim_history(resp, 4);
    if !over_budget(resp) {
        return;
    }
    trim_completed_leases(resp, 0);
    if !over_budget(resp) {
        return;
    }
    trim_history(resp, 0);
    if !over_budget(resp) {
        return;
    }
    // Compact `scene` to a director-useful summary first (preserving actor IDs,
    // coordinates, postures, leases, and stage bounds) before dropping bookmarks
    // or falling back to an actor_count-only stub.
    if let Some(obj) = resp.as_object_mut()
        && let Some(scene) = obj.get("scene").and_then(Value::as_object)
    {
        let director_scene = compact_stage_scene_director_summary(scene);
        obj.insert("scene".into(), director_scene);
    }
    if !over_budget(resp) {
        return;
    }
    trim_bookmarks(resp, STAGE_BOOKMARKS_TAIL_KEEP);
    if !over_budget(resp) {
        return;
    }
    trim_bookmarks(resp, 4);
    if !over_budget(resp) {
        return;
    }
    trim_bookmarks(resp, 0);
    if !over_budget(resp) {
        return;
    }
    if let Some(obj) = resp.as_object_mut()
        && let Some(scene) = obj.get("scene").and_then(Value::as_object)
    {
        let minimal_scene = compact_stage_scene_minimal_stub(scene);
        obj.insert("scene".into(), minimal_scene);
    }
    if !over_budget(resp) {
        return;
    }
    // Drop optional stderr altogether if still over budget, then bound note/error.
    if let Some(obj) = resp.as_object_mut() {
        obj.remove("stderr");
    }
    if !over_budget(resp) {
        return;
    }
    truncate_str_field(resp, "note", 140);
    truncate_str_field(resp, "error", 160);
    if !over_budget(resp) {
        return;
    }
    // Final mandatory-envelope fallback: retain only essential stage status,
    // export, snapshot, and failure keys so the generic controller fitter never
    // strips them.
    if let Some(obj) = resp.as_object() {
        let mut essential = serde_json::Map::new();
        for key in [
            "schema_version",
            "ok",
            "op",
            "source",
            "sim_tick",
            "sim_seconds",
            "condition_matched",
            "steps_taken",
            "matched_tick",
            "rewound_from_tick",
            "entries_removed",
            "truncated",
            "history_len",
            "history_omitted",
            "bookmarks_omitted",
            "bookmarks_total",
            "timed_out",
            "session_closed",
            "export_outcome",
            "cleanup_uncertain",
            "film_result",
            "snapshot_image",
            "snapshot_attach_error",
            "error",
            "note",
        ] {
            if let Some(v) = obj.get(key) {
                essential.insert(key.into(), v.clone());
            }
        }
        essential.insert("stage_compacted".into(), json!(true));
        *resp = Value::Object(essential);
    }
    if over_budget(resp) {
        truncate_str_field(resp, "error", 80);
        truncate_str_field(resp, "snapshot_attach_error", 80);
        if let Some(obj) = resp.as_object_mut() {
            obj.remove("note");
        }
    }
    if over_budget(resp)
        && let Some(obj) = resp.as_object_mut()
    {
        // Compact oversized `film_result` to essential status + path summary.
        if let Some(fr) = obj.get("film_result").and_then(Value::as_object) {
            let mut slim = serde_json::Map::new();
            for k in ["ok", "output_path", "error"] {
                if let Some(v) = fr.get(k) {
                    slim.insert(k.into(), v.clone());
                }
            }
            obj.insert("film_result".into(), Value::Object(slim));
        }
    }
    if over_budget(resp) {
        // Absolute hard bound: validate retained scalar types (so even malformed
        // payloads like a 3,000-character `sim_tick` cannot evade compaction) and
        // drop non-mandatory fields until `encoded_stage_tool_message_bytes <= max_encoded`.
        if let Some(obj) = resp.as_object_mut() {
            if !obj.get("ok").is_none_or(Value::is_boolean) {
                obj.remove("ok");
            }
            for ukey in [
                "sim_tick",
                "schema_version",
                "history_len",
                "steps_taken",
                "matched_tick",
                "rewound_from_tick",
                "entries_removed",
            ] {
                if obj.get(ukey).is_some_and(|v| v.as_u64().is_none()) {
                    obj.remove(ukey);
                }
            }
            if !obj
                .get("sim_seconds")
                .is_none_or(|v| v.as_f64().is_some_and(f64::is_finite))
            {
                obj.remove("sim_seconds");
            }
            for bkey in [
                "timed_out",
                "session_closed",
                "cleanup_uncertain",
                "truncated",
            ] {
                if !obj.get(bkey).is_none_or(Value::is_boolean) {
                    obj.remove(bkey);
                }
            }
            if obj
                .get("condition_matched")
                .is_some_and(|v| !v.is_boolean() && !v.is_null())
            {
                obj.remove("condition_matched");
            }
            if let Some(op) = obj.get("op")
                && !op.is_string()
            {
                obj.remove("op");
            }
            if let Some(eo) = obj.get("export_outcome")
                && !eo.is_string()
            {
                obj.remove("export_outcome");
            }
        }
        truncate_str_field(resp, "op", 32);
        truncate_str_field(resp, "source", 16);
        truncate_str_field(resp, "export_outcome", 32);
        for optional in [
            "snapshot_attach_error",
            "snapshot_image",
            "film_result",
            "history_omitted",
            "bookmarks_omitted",
            "bookmarks_total",
            "history_len",
            "sim_seconds",
            "source",
            "schema_version",
            "sim_tick",
        ] {
            if !over_budget(resp) {
                break;
            }
            if let Some(obj) = resp.as_object_mut() {
                obj.remove(optional);
            }
        }
        if over_budget(resp) {
            truncate_str_field(resp, "error", 48);
        }
        if over_budget(resp)
            && let Some(obj) = resp.as_object_mut()
        {
            obj.remove("error");
        }
    }
}

enum StageExchangeErrorKind {
    TimedOut,
    Cancelled,
    Transport(String),
}

struct StageExchangeError {
    dispatched: bool,
    kind: StageExchangeErrorKind,
}

impl StageExchangeError {
    fn transport(dispatched: bool, msg: impl Into<String>) -> Self {
        Self {
            dispatched,
            kind: StageExchangeErrorKind::Transport(msg.into()),
        }
    }

    fn into_json(self, op: &str, stderr: String, cleanup_uncertain: bool) -> Value {
        // N1: ANY failure after a `finish` request was dispatched leaves the
        // MP4 export outcome uncertain (not just timeout/cancellation).
        let uncertain_export = op == "finish" && self.dispatched;
        let (timed_out, mut error) = match self.kind {
            StageExchangeErrorKind::TimedOut => {
                (true, "stage session request timed out".to_owned())
            }
            StageExchangeErrorKind::Cancelled => {
                (false, "stage session request cancelled".to_owned())
            }
            StageExchangeErrorKind::Transport(msg) => (false, msg),
        };
        if stderr.contains("--stage-session") && stderr.contains("unexpected argument") {
            error.push_str(
                " (hint: installed engine-client appears too old for `--stage-session`; rebuild/install Space Wars or pass --engine-client)",
            );
        }
        let mut out = json!({
            "ok": false,
            "op": op,
            "timed_out": timed_out,
            "session_closed": true,
            "error": error,
        });
        if uncertain_export {
            out["export_outcome"] = json!("uncertain");
            out["note"] = json!(
                "stage session ended after dispatching MP4 export; check the configured film directory for a possibly completed or partial file"
            );
        }
        if cleanup_uncertain {
            out["cleanup_uncertain"] = json!(true);
        }
        if !stderr.is_empty() {
            out["stderr"] = json!(stderr);
        }
        out
    }
}

fn resolve_stage_supervisor_bin(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "configured stage supervisor binary does not exist: {}",
            path.display()
        )
        .into());
    }
    if let Some(env_path) = std::env::var_os(STAGE_SUPERVISOR_BIN_ENV) {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("playtime-stage-supervisor");
        if sibling.is_file() {
            return Ok(sibling);
        }
        if dir.file_name().is_some_and(|n| n == "deps")
            && let Some(parent) = dir.parent()
        {
            let target_sibling = parent.join("playtime-stage-supervisor");
            if target_sibling.is_file() {
                return Ok(target_sibling);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let installed = PathBuf::from(home).join(".local/bin/playtime-stage-supervisor");
        if installed.is_file() {
            return Ok(installed);
        }
    }
    let from_path = PathBuf::from("playtime-stage-supervisor");
    if binary_resolvable(&from_path) {
        return Ok(from_path);
    }
    Err(
        "playtime-stage-supervisor binary not found (required for isolated stage-session process-tree supervision; build/install `playtime-stage-supervisor` or set PLAYTIME_STAGE_SUPERVISOR_BIN)"
            .into(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SupervisorEvent {
    Ready,
    SpawnError(String),
    Cleaned {
        confirmed: bool,
        leader_exited_early: bool,
        exit_code: Option<i32>,
    },
    Disconnected,
    Malformed(String),
}

/// Cancellation-safe, bounded newline-delimited frame reader.
///
/// Partial bytes read before a `tokio::select!` cancellation are retained in
/// `self.buf` so resuming on a subsequent read never drops bytes or corrupts
/// JSON-lines framing (B4).
struct BoundedLineReader<R> {
    inner: BufReader<R>,
    buf: Vec<u8>,
    max_bytes: usize,
}

impl<R: tokio::io::AsyncRead> BoundedLineReader<R> {
    fn new(reader: R, max_bytes: usize) -> Self {
        Self {
            inner: BufReader::new(reader),
            buf: Vec::new(),
            max_bytes,
        }
    }

    fn has_buffered(&self) -> bool {
        !self.buf.is_empty() || !self.inner.buffer().is_empty()
    }

    fn inner_ref(&self) -> &R {
        self.inner.get_ref()
    }
}

impl<R: tokio::io::AsyncRead + Unpin> BoundedLineReader<R> {
    async fn next_line(&mut self) -> std::result::Result<String, StageExchangeError> {
        // `self.buf` only ever holds newline-free partial bytes from earlier
        // iterations, so scan only newly arriving chunks (strictly O(N)).
        loop {
            let available = self.inner.fill_buf().await.map_err(|e| {
                StageExchangeError::transport(
                    true,
                    format!("stage-session stream read failed: {e}"),
                )
            })?;
            if available.is_empty() {
                if self.buf.is_empty() {
                    return Err(StageExchangeError::transport(
                        true,
                        "stage-session process exited before replying",
                    ));
                }
                return Err(StageExchangeError::transport(
                    true,
                    "stage-session process exited mid-frame (missing trailing newline)",
                ));
            }
            if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
                if self.buf.len() + nl_pos + 1 > self.max_bytes {
                    self.buf.clear();
                    return Err(StageExchangeError::transport(
                        true,
                        format!(
                            "stage-session response line exceeded {} byte limit",
                            self.max_bytes
                        ),
                    ));
                }
                self.buf.extend_from_slice(&available[..=nl_pos]);
                self.inner.consume(nl_pos + 1);
                let line_bytes = std::mem::take(&mut self.buf);
                return String::from_utf8(line_bytes).map_err(|e| {
                    StageExchangeError::transport(
                        true,
                        format!("stage-session emitted non-UTF-8 response: {e}"),
                    )
                });
            }
            let len = available.len();
            if self.buf.len() + len > self.max_bytes {
                self.buf.clear();
                return Err(StageExchangeError::transport(
                    true,
                    format!(
                        "stage-session response line exceeded {} byte limit",
                        self.max_bytes
                    ),
                ));
            }
            self.buf.extend_from_slice(available);
            self.inner.consume(len);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupResolution {
    Settled,
    Uncertain,
}

/// Authoritative exit-status + receipt verification for `PendingStageCleanup` (B1.5).
///
/// Only accepts:
/// - `exit_code == Some(3)` (clean pre-spawn error: zero child ever created) when
///   neither `saw_ready` nor any `cleaned` receipt was observed.
/// - `exit_code == Some(0)` (supervisor confirmed `ECHILD`) when either no control
///   channel was ever established OR `confirmed_event == Some(true)` was observed.
///
/// Rejects exit 1, exit 2, signal termination (`exit_code == None`), and any
/// contradictory receipt/handshake/exit combination as `Uncertain`.
fn resolve_stage_cleanup_status(
    had_control_channel: bool,
    saw_ready: bool,
    confirmed_event: Option<bool>,
    exit_code: Option<i32>,
) -> CleanupResolution {
    match exit_code {
        Some(3) => {
            if saw_ready || confirmed_event.is_some() {
                CleanupResolution::Uncertain
            } else {
                CleanupResolution::Settled
            }
        }
        Some(0) => {
            if had_control_channel {
                if confirmed_event == Some(true) {
                    CleanupResolution::Settled
                } else {
                    CleanupResolution::Uncertain
                }
            } else if confirmed_event == Some(false) {
                CleanupResolution::Uncertain
            } else {
                CleanupResolution::Settled
            }
        }
        _ => CleanupResolution::Uncertain,
    }
}

fn ensure_stage_reaper_started()
-> std::result::Result<std::sync::mpsc::Sender<std::process::Child>, String> {
    use std::sync::Mutex as StdMutex;
    use std::sync::mpsc::{self, RecvTimeoutError};

    static REAPER_TX: StdMutex<Option<mpsc::Sender<std::process::Child>>> = StdMutex::new(None);
    let mut guard = REAPER_TX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref tx) = *guard {
        return Ok(tx.clone());
    }
    let (tx, rx) = mpsc::channel::<std::process::Child>();
    std::thread::Builder::new()
        .name("playtime-stage-reaper".into())
        .spawn(move || {
            let mut children: Vec<std::process::Child> = Vec::new();
            loop {
                if children.is_empty() {
                    match rx.recv() {
                        Ok(c) => children.push(c),
                        Err(_) => break,
                    }
                } else {
                    match rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(c) => children.push(c),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {}
                    }
                }
                while let Ok(c) = rx.try_recv() {
                    children.push(c);
                }
                children.retain_mut(|c| match c.try_wait() {
                    Ok(Some(_)) => false,
                    Ok(None) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => true,
                    Err(_) => false,
                });
            }
        })
        .map_err(|e| format!("failed spawning pre-established stage reaper thread: {e}"))?;
    *guard = Some(tx.clone());
    Ok(tx)
}

/// Hands an unreaped `playtime-stage-supervisor` `std::process::Child` to the
/// pre-established, wait-only reaper service so dropping a workspace or
/// pending cleanup handle never leaves a zombie and never risks per-child
/// thread exhaustion (B1.5a). Closes any inherited pipes immediately so the
/// child cannot block on a full pipe buffer.
fn reap_child_in_background(mut child: std::process::Child) {
    let _ = child.stdin.take();
    let _ = child.stdout.take();
    let _ = child.stderr.take();
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Ok(tx) = ensure_stage_reaper_started()
        && let Err(std::sync::mpsc::SendError(still_child)) = tx.send(child)
    {
        // Retain ownership in a bounded local wait-only loop if the channel ever
        // closed unexpectedly; never drop a live child after a single poll.
        let _ = std::thread::Builder::new()
            .name("playtime-stage-reaper-fallback".into())
            .spawn(move || {
                let mut c = still_child;
                let _ = c.wait();
            });
    }
}

async fn read_supervisor_event<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BoundedLineReader<R>,
) -> SupervisorEvent {
    let line = match reader.next_line().await {
        Ok(text) => text,
        Err(_) => return SupervisorEvent::Disconnected,
    };
    let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
        return SupervisorEvent::Malformed(line.trim().to_owned());
    };
    match val.get("event").and_then(Value::as_str) {
        Some("ready") => SupervisorEvent::Ready,
        Some("spawn_error") => SupervisorEvent::SpawnError(
            val.get("error")
                .and_then(Value::as_str)
                .unwrap_or("stage supervisor failed to spawn engine-client")
                .to_owned(),
        ),
        Some("cleaned") => SupervisorEvent::Cleaned {
            confirmed: val
                .get("confirmed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            leader_exited_early: val
                .get("leader_exited_early")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            exit_code: val
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok()),
        },
        _ => SupervisorEvent::Malformed(line.trim().to_owned()),
    }
}

/// Retained cleanup handle for a stage session supervised by a dedicated
/// `playtime-stage-supervisor` process. Owns a plain `std::process::Child`
/// (zero Tokio child-reaper registration loss) and settles ONLY when BOTH the
/// supervisor exit status (`0` or pre-spawn `3`) AND control-socket receipt
/// satisfy `resolve_stage_cleanup_status` (B1.5).
struct PendingStageCleanup {
    #[cfg(unix)]
    control_writer: Option<tokio::net::unix::OwnedWriteHalf>,
    #[cfg(unix)]
    control_reader: Option<BoundedLineReader<tokio::net::unix::OwnedReadHalf>>,
    supervisor: Option<std::process::Child>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    session_root: PathBuf,
    /// Exact teardown command bytes (`b"graceful\n"` or `b"terminate\n"`, or
    /// empty if already sent / no control channel) and cancellation-safe byte
    /// offset advanced ONLY after `write()` completes (B1.5).
    command_bytes: &'static [u8],
    command_written: usize,
    write_deadline: Option<Instant>,
    had_control_channel: bool,
    saw_ready: bool,
    confirmed_event: Option<bool>,
    leader_exit_code: Option<i32>,
    supervisor_reaped: bool,
    supervisor_exit_code: Option<i32>,
    settled: bool,
    permanently_uncertain: bool,
}

impl Drop for PendingStageCleanup {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        // Dropping `control_writer` signals EOF to `playtime-stage-supervisor`,
        // which immediately kills & reaps all descendants until ECHILD and
        // removes owned temp paths on its own.
        #[cfg(unix)]
        self.control_writer.take();
        if let Some(mut sup) = self.supervisor.take() {
            match sup.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) => reap_child_in_background(sup),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    reap_child_in_background(sup);
                }
                Err(_) => {}
            }
        }
        if self.settled && !self.session_root.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.session_root);
        }
    }
}

impl PendingStageCleanup {
    #[cfg(unix)]
    fn from_unconnected_child(supervisor: std::process::Child, session_root: PathBuf) -> Self {
        Self {
            control_writer: None,
            control_reader: None,
            supervisor: Some(supervisor),
            stderr_task: None,
            session_root,
            command_bytes: b"",
            command_written: 0,
            write_deadline: None,
            had_control_channel: false,
            saw_ready: false,
            confirmed_event: None,
            leader_exit_code: None,
            supervisor_reaped: false,
            supervisor_exit_code: None,
            settled: false,
            permanently_uncertain: false,
        }
    }

    fn is_settled(&self) -> bool {
        self.settled
    }

    async fn try_reap_supervisor(&mut self, deadline: Instant) -> bool {
        if self.supervisor_reaped {
            return true;
        }
        let Some(sup) = self.supervisor.as_mut() else {
            self.supervisor_reaped = true;
            return true;
        };
        loop {
            match sup.try_wait() {
                Ok(Some(status)) => {
                    self.supervisor_exit_code = status.code();
                    self.supervisor = None;
                    self.supervisor_reaped = true;
                    return true;
                }
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    // Ownership lost (e.g. ECHILD): record uncertainty rather than
                    // silently treating as clean exit.
                    self.supervisor_exit_code = None;
                    self.supervisor = None;
                    self.supervisor_reaped = true;
                    self.permanently_uncertain = true;
                    return true;
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
        }
    }

    async fn await_cleaned(&mut self, deadline: Instant) -> bool {
        if self.settled {
            if !self.session_root.as_os_str().is_empty() {
                let _ = fs::remove_dir_all(&self.session_root);
            }
            return true;
        }
        if self.permanently_uncertain {
            // Keep attempting to reap the supervisor handle so we never leak a
            // zombie, while preserving the unresolved-session fence.
            let _ = self.try_reap_supervisor(deadline).await;
            return false;
        }

        #[cfg(unix)]
        {
            if self.had_control_channel && self.confirmed_event.is_none() {
                // B1.5: Cancellation-safe command write. Advance `command_written`
                // ONLY after `writer.write()` succeeds; if the future is dropped
                // mid-poll, the exact unwritten suffix remains pending for retry.
                while self.command_written < self.command_bytes.len() {
                    let Some(writer) = self.control_writer.as_mut() else {
                        self.command_written = self.command_bytes.len();
                        break;
                    };
                    let write_cap = *self
                        .write_deadline
                        .get_or_insert_with(|| Instant::now() + Duration::from_millis(150));
                    let step_deadline = deadline.min(write_cap);
                    let rem = &self.command_bytes[self.command_written..];
                    match tokio::time::timeout_at(step_deadline, writer.write(rem)).await {
                        Ok(Ok(0)) | Ok(Err(_)) => {
                            // Broken control socket: drop writer so supervisor sees EOF.
                            self.control_writer.take();
                            self.command_written = self.command_bytes.len();
                            break;
                        }
                        Ok(Ok(n)) => {
                            self.command_written += n;
                        }
                        Err(_) => {
                            if Instant::now() >= write_cap {
                                // Write cap expired: drop writer to trigger EOF escalation
                                // and continue waiting for supervisor receipt/reap.
                                self.control_writer.take();
                                self.command_written = self.command_bytes.len();
                                break;
                            }
                            // Caller's short deadline expired before write cap: keep
                            // writer and exact `command_written` offset for retry.
                            return false;
                        }
                    }
                }

                if let Some(reader) = self.control_reader.as_mut() {
                    loop {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return false;
                        }
                        match tokio::time::timeout(remaining, read_supervisor_event(reader)).await {
                            Ok(SupervisorEvent::Cleaned {
                                confirmed,
                                exit_code,
                                ..
                            }) => {
                                self.confirmed_event = Some(confirmed);
                                if exit_code.is_some() {
                                    self.leader_exit_code = exit_code;
                                }
                                self.control_writer.take();
                                break;
                            }
                            Ok(SupervisorEvent::SpawnError(_)) => {
                                // Do NOT mark confirmed from `SpawnError` alone;
                                // close control and require exit code 3 on reap.
                                self.control_writer.take();
                                break;
                            }
                            Ok(SupervisorEvent::Disconnected | SupervisorEvent::Malformed(_)) => {
                                self.control_writer.take();
                                break;
                            }
                            Ok(SupervisorEvent::Ready) => {
                                self.saw_ready = true;
                                continue;
                            }
                            Err(_) => return false,
                        }
                    }
                }
            } else {
                // Pre-accept or already-received receipt: ensure EOF is signaled.
                self.control_writer.take();
            }

            if !self.try_reap_supervisor(deadline).await {
                return false;
            }
            if let Some(mut task) = self.stderr_task.take()
                && tokio::time::timeout(Duration::from_millis(150), &mut task)
                    .await
                    .is_err()
            {
                task.abort();
            }

            match resolve_stage_cleanup_status(
                self.had_control_channel,
                self.saw_ready,
                self.confirmed_event,
                self.supervisor_exit_code,
            ) {
                CleanupResolution::Settled => {
                    self.settled = true;
                    if !self.session_root.as_os_str().is_empty() {
                        let _ = fs::remove_dir_all(&self.session_root);
                    }
                    true
                }
                CleanupResolution::Uncertain => {
                    self.permanently_uncertain = true;
                    false
                }
            }
        }
        #[cfg(not(unix))]
        {
            self.permanently_uncertain = true;
            false
        }
    }
}

/// Choose a short base temp directory so `<base>/pt-stg-<16hex>/c.sock` always
/// stays well below Linux's 107-byte `sun_path` limit (N7).
fn short_stage_session_base_dir() -> PathBuf {
    let base = std::env::temp_dir();
    if base.as_os_str().len() <= 64 {
        return base;
    }
    #[cfg(unix)]
    {
        let fallback = PathBuf::from("/tmp");
        if fallback.is_dir() {
            return fallback;
        }
    }
    base
}

/// Persistent `engine-client --stage-session` session owned through a dedicated
/// per-session `playtime-stage-supervisor` helper process.
///
/// `playtime-chat` never sets `PR_SET_CHILD_SUBREAPER`, never scans `/proc`,
/// and never issues raw numeric `kill` / `kill_process_group` calls for stage
/// sessions. All process-tree isolation, kernel-verified `waitid(P_PIDFD)` +
/// `pidfd_send_signal` teardown, and `wait(-1)` `ECHILD` reaping happen inside
/// the dedicated supervisor process (isolated in its own process group).
struct StageSessionProcess {
    supervisor: Option<std::process::Child>,
    #[cfg(unix)]
    control_writer: Option<tokio::net::unix::OwnedWriteHalf>,
    #[cfg(unix)]
    control_reader: Option<BoundedLineReader<tokio::net::unix::OwnedReadHalf>>,
    #[cfg(unix)]
    stdin: Option<tokio::net::unix::pipe::Sender>,
    #[cfg(not(unix))]
    stdin: Option<tokio::process::ChildStdin>,
    #[cfg(unix)]
    stdout: BoundedLineReader<tokio::net::unix::pipe::Receiver>,
    #[cfg(not(unix))]
    stdout: BoundedLineReader<tokio::process::ChildStdout>,
    stderr_buf: Arc<std::sync::Mutex<Vec<u8>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    session_root: PathBuf,
    engine_tmp_raw: PathBuf,
    engine_tmp_canon: PathBuf,
    #[cfg(unix)]
    snapshot_root_fd: fs::File,
    next_request_id: u64,
    poisoned: bool,
    had_control_channel: bool,
    saw_ready: bool,
    supervisor_cleaned: Option<bool>,
    leader_exit_code: Option<i32>,
}

impl Drop for StageSessionProcess {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        // Dropping `stdin` and `control_writer` triggers immediate EOF-driven
        // tree teardown + ECHILD reaping inside `playtime-stage-supervisor`.
        self.stdin.take();
        #[cfg(unix)]
        self.control_writer.take();

        // B1.5a: Never drop a live `std::process::Child` without arranging
        // non-signaling reaping, so dropping a workspace never leaves a zombie.
        let mut reaped_exit_zero = false;
        if let Some(mut sup) = self.supervisor.take() {
            match sup.try_wait() {
                Ok(Some(st)) => {
                    reaped_exit_zero = st.code() == Some(0);
                }
                Ok(None) => reap_child_in_background(sup),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    reap_child_in_background(sup);
                }
                Err(_) => {}
            }
        }
        if self.supervisor_cleaned == Some(true)
            && reaped_exit_zero
            && !self.session_root.as_os_str().is_empty()
        {
            let _ = fs::remove_dir_all(&self.session_root);
        }
    }
}

type StageLaunchResult<L> =
    std::result::Result<(StageSessionProcess, L), (String, Option<Box<PendingStageCleanup>>)>;

impl StageSessionProcess {
    /// Synchronously spawns `playtime-stage-supervisor` with `--stage-session`.
    #[cfg(unix)]
    fn launch_sync(
        engine_client: &Path,
        explicit_supervisor_bin: Option<&Path>,
        film_dir: Option<&Path>,
        no_narration: bool,
    ) -> StageLaunchResult<tokio::net::UnixListener> {
        let mut program_args = vec![OsString::from("--stage-session")];
        if let Some(dir) = film_dir {
            program_args.push(OsString::from("--film-dir"));
            program_args.push(dir.as_os_str().to_owned());
        }
        if no_narration {
            program_args.push(OsString::from("--film-no-narration"));
        }
        Self::launch_sync_args(engine_client, &program_args, explicit_supervisor_bin)
    }

    /// Synchronously creates private directories, binds the control socket,
    /// spawns `playtime-stage-supervisor` via `std::process::Command` in its own
    /// process group (B1.4), and registers async pipes WITHOUT ever dropping a
    /// spawned child handle on pipe-registration error (B1.5).
    #[cfg(unix)]
    fn launch_sync_args(
        program: &Path,
        program_args: &[OsString],
        explicit_supervisor_bin: Option<&Path>,
    ) -> StageLaunchResult<tokio::net::UnixListener> {
        use rustix::fs::{Mode, OFlags, openat};
        use std::os::fd::OwnedFd;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::os::unix::process::CommandExt;

        // Establish wait-only reaper service BEFORE spawning any supervisor so
        // resource exhaustion fails closed pre-spawn rather than dropping children.
        ensure_stage_reaper_started().map_err(|e| (e, None))?;
        let supervisor_bin = resolve_stage_supervisor_bin(explicit_supervisor_bin)
            .map_err(|e| (e.to_string(), None))?;
        let token = playtime_local::Token::generate()
            .map_err(|e| (format!("failed generating stage-session token: {e}"), None))?;
        let short_id = &token.expose()[..16.min(token.expose().len())];
        let session_root = short_stage_session_base_dir().join(format!("pt-stg-{short_id}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&session_root)
            .map_err(|e| {
                (
                    format!(
                        "failed creating private stage-session dir {}: {e}",
                        session_root.display()
                    ),
                    None,
                )
            })?;

        let engine_tmp_raw = session_root.join("t");
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&engine_tmp_raw) {
            let _ = fs::remove_dir_all(&session_root);
            return Err((
                format!(
                    "failed creating private stage engine temp dir {}: {e}",
                    engine_tmp_raw.display()
                ),
                None,
            ));
        }

        let engine_tmp_canon = match fs::canonicalize(&engine_tmp_raw) {
            Ok(p) => p,
            Err(e) => {
                let _ = fs::remove_dir_all(&session_root);
                return Err((
                    format!(
                        "failed canonicalizing stage engine temp dir {}: {e}",
                        engine_tmp_raw.display()
                    ),
                    None,
                ));
            }
        };
        let snapshot_root_fd = match openat(
            rustix::fs::CWD,
            &engine_tmp_canon,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fs::File::from(fd),
            Err(e) => {
                let _ = fs::remove_dir_all(&session_root);
                return Err((
                    format!(
                        "failed opening stage snapshot root {}: {e}",
                        engine_tmp_canon.display()
                    ),
                    None,
                ));
            }
        };

        let control_sock_path = session_root.join("c.sock");
        let listener = match tokio::net::UnixListener::bind(&control_sock_path) {
            Ok(l) => l,
            Err(e) => {
                let _ = fs::remove_dir_all(&session_root);
                return Err((
                    format!(
                        "failed binding supervisor control socket {}: {e}",
                        control_sock_path.display()
                    ),
                    None,
                ));
            }
        };
        if let Err(e) = fs::set_permissions(&control_sock_path, fs::Permissions::from_mode(0o600)) {
            drop(listener);
            let _ = fs::remove_dir_all(&session_root);
            return Err((format!("failed securing control socket: {e}"), None));
        }

        let mut cmd = std::process::Command::new(&supervisor_bin);
        cmd.arg("--control-sock")
            .arg(&control_sock_path)
            .arg("--tmp-dir")
            .arg(&engine_tmp_canon)
            .arg("--")
            .arg(program)
            .args(program_args)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut supervisor = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                drop(listener);
                let _ = fs::remove_dir_all(&session_root);
                return Err((
                    format!(
                        "failed to spawn stage supervisor {}: {err}",
                        supervisor_bin.display()
                    ),
                    None,
                ));
            }
        };

        // From this point on, `supervisor` is a live OS child: ANY failure
        // converts it into `Some(Box<PendingStageCleanup>)` so ownership is NEVER lost.
        let std_stdin = match supervisor.stdin.take() {
            Some(s) => s,
            None => {
                drop(listener);
                return Err((
                    "failed capturing supervised stage-session stdin".into(),
                    Some(Box::new(PendingStageCleanup::from_unconnected_child(
                        supervisor,
                        session_root,
                    ))),
                ));
            }
        };
        let std_stdout = match supervisor.stdout.take() {
            Some(s) => s,
            None => {
                drop(listener);
                return Err((
                    "failed capturing supervised stage-session stdout".into(),
                    Some(Box::new(PendingStageCleanup::from_unconnected_child(
                        supervisor,
                        session_root,
                    ))),
                ));
            }
        };
        let std_stderr = match supervisor.stderr.take() {
            Some(s) => s,
            None => {
                drop(listener);
                return Err((
                    "failed capturing supervised stage-session stderr".into(),
                    Some(Box::new(PendingStageCleanup::from_unconnected_child(
                        supervisor,
                        session_root,
                    ))),
                ));
            }
        };

        let stdin = match tokio::net::unix::pipe::Sender::from_owned_fd(OwnedFd::from(std_stdin)) {
            Ok(s) => s,
            Err(e) => {
                drop(listener);
                return Err((
                    format!("failed registering stage-session stdin pipe: {e}"),
                    Some(Box::new(PendingStageCleanup::from_unconnected_child(
                        supervisor,
                        session_root,
                    ))),
                ));
            }
        };
        let stdout =
            match tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(std_stdout)) {
                Ok(s) => s,
                Err(e) => {
                    drop(listener);
                    return Err((
                        format!("failed registering stage-session stdout pipe: {e}"),
                        Some(Box::new(PendingStageCleanup::from_unconnected_child(
                            supervisor,
                            session_root,
                        ))),
                    ));
                }
            };
        let mut stderr =
            match tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(std_stderr)) {
                Ok(s) => s,
                Err(e) => {
                    drop(listener);
                    return Err((
                        format!("failed registering stage-session stderr pipe: {e}"),
                        Some(Box::new(PendingStageCleanup::from_unconnected_child(
                            supervisor,
                            session_root,
                        ))),
                    ));
                }
            };

        let stderr_buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let buf_clone = Arc::clone(&stderr_buf);
        let stderr_task = tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut guard = buf_clone.lock().unwrap_or_else(|e| e.into_inner());
                        guard.extend_from_slice(&chunk[..n]);
                        if guard.len() > MAX_STDERR_BYTES {
                            let excess = guard.len() - MAX_STDERR_BYTES;
                            guard.drain(..excess);
                        }
                    }
                }
            }
        });

        Ok((
            Self {
                supervisor: Some(supervisor),
                control_writer: None,
                control_reader: None,
                stdin: Some(stdin),
                stdout: BoundedLineReader::new(stdout, MAX_STAGE_SESSION_RESPONSE_BYTES),
                stderr_buf,
                stderr_task: Some(stderr_task),
                session_root,
                engine_tmp_raw,
                engine_tmp_canon,
                snapshot_root_fd,
                next_request_id: 1,
                poisoned: true, // Cleared only after handshake `ready` succeeds.
                had_control_channel: false,
                saw_ready: false,
                supervisor_cleaned: None,
                leader_exit_code: None,
            },
            listener,
        ))
    }

    #[cfg(not(unix))]
    fn launch_sync(
        _engine_client: &Path,
        _explicit_supervisor_bin: Option<&Path>,
        _film_dir: Option<&Path>,
        _no_narration: bool,
    ) -> StageLaunchResult<()> {
        Err((
            "interactive stage session supervision requires Unix/Linux support".into(),
            None,
        ))
    }

    #[cfg(not(unix))]
    fn launch_sync_args(
        _program: &Path,
        _program_args: &[OsString],
        _explicit_supervisor_bin: Option<&Path>,
    ) -> StageLaunchResult<()> {
        Err((
            "interactive stage session supervision requires Unix/Linux support".into(),
            None,
        ))
    }

    #[cfg(unix)]
    async fn complete_handshake(
        &mut self,
        listener: tokio::net::UnixListener,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> std::result::Result<(), String> {
        let startup_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
        let accepted = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("stage supervisor startup cancelled".to_owned()),
            _ = tokio::time::sleep_until(startup_deadline) => {
                Err("timed out waiting for stage supervisor handshake".to_owned())
            }
            res = listener.accept() => res.map(|(stream, _)| stream).map_err(|e| {
                format!("failed accepting stage supervisor control socket: {e}")
            }),
        };
        drop(listener);

        let stream = accepted?;
        let (read_half, write_half) = stream.into_split();
        self.control_reader = Some(BoundedLineReader::new(read_half, 16 * 1024));
        self.control_writer = Some(write_half);
        self.had_control_channel = true;

        let reader = self.control_reader.as_mut().unwrap();
        let ready_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("stage supervisor startup cancelled".to_owned()),
            _ = tokio::time::sleep_until(startup_deadline) => {
                Err("timed out waiting for stage supervisor ready event".to_owned())
            }
            ev = read_supervisor_event(reader) => Ok(ev),
        };

        // B1.5: Keep handshake errors strictly separate from cleanup evidence.
        // Never set `supervisor_cleaned = Some(true)` on timeout or `SpawnError`;
        // PendingStageCleanup must always reap and verify the supervisor exit status.
        match ready_res? {
            SupervisorEvent::Ready => {
                self.saw_ready = true;
                self.poisoned = false;
                Ok(())
            }
            SupervisorEvent::SpawnError(err) => Err(err),
            SupervisorEvent::Cleaned {
                confirmed,
                exit_code,
                ..
            } => {
                self.supervisor_cleaned = Some(confirmed);
                if exit_code.is_some() {
                    self.leader_exit_code = exit_code;
                }
                Err("stage supervisor exited during startup handshake".into())
            }
            other => Err(format!("stage supervisor failed handshake ({other:?})")),
        }
    }

    #[cfg(not(unix))]
    async fn complete_handshake(
        &mut self,
        _listener: (),
        _deadline: Instant,
        _cancel: CancellationToken,
    ) -> std::result::Result<(), String> {
        Err("interactive stage session supervision requires Unix/Linux support".into())
    }

    fn has_unsolicited_stdout(&self) -> bool {
        if self.stdout.has_buffered() {
            return true;
        }
        #[cfg(unix)]
        {
            let mut fds = [rustix::event::PollFd::new(
                self.stdout.inner_ref(),
                rustix::event::PollFlags::IN,
            )];
            let zero = rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            if matches!(rustix::event::poll(&mut fds, Some(&zero)), Ok(n) if n > 0) {
                return !fds[0].revents().is_empty();
            }
        }
        false
    }

    fn control_has_pending_event(&self) -> bool {
        #[cfg(unix)]
        {
            let Some(reader) = self.control_reader.as_ref() else {
                return true;
            };
            if reader.has_buffered() {
                return true;
            }
            let stream: &tokio::net::UnixStream = reader.inner_ref().as_ref();
            let mut fds = [rustix::event::PollFd::new(
                stream,
                rustix::event::PollFlags::IN,
            )];
            let zero = rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            if matches!(rustix::event::poll(&mut fds, Some(&zero)), Ok(n) if n > 0) {
                return !fds[0].revents().is_empty();
            }
        }
        false
    }

    fn is_poisoned_or_dead(&mut self) -> bool {
        self.poisoned || self.supervisor_cleaned.is_some() || self.control_has_pending_event()
    }

    fn stderr_tail(&self) -> String {
        let guard = self.stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).trim().to_owned()
    }

    /// Opens a snapshot file strictly within this session's private engine temp
    /// root, rejecting symlinked ancestors, leaf symlinks, path traversal, and
    /// non-regular files.
    fn open_snapshot_file(&self, snapshot_path: &Path) -> std::result::Result<fs::File, String> {
        let rel = snapshot_path
            .strip_prefix(&self.engine_tmp_canon)
            .or_else(|_| snapshot_path.strip_prefix(&self.engine_tmp_raw))
            .map_err(|_| {
                format!(
                    "snapshot path {} is outside session snapshot root {}",
                    snapshot_path.display(),
                    self.engine_tmp_canon.display()
                )
            })?;
        let mut segments = Vec::new();
        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(seg) => segments.push(seg),
                _ => {
                    return Err(format!(
                        "snapshot path {} contains disallowed path component",
                        snapshot_path.display()
                    ));
                }
            }
        }
        if segments.is_empty() {
            return Err("snapshot path points to session root directory".into());
        }

        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, openat};
            let mut dir_fd: Option<fs::File> = None;
            for dir_seg in &segments[..segments.len() - 1] {
                let parent = dir_fd.as_ref().unwrap_or(&self.snapshot_root_fd);
                let next = openat(
                    parent,
                    *dir_seg,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| {
                    format!(
                        "failed traversing snapshot directory component {}: {e}",
                        dir_seg.to_string_lossy()
                    )
                })?;
                dir_fd = Some(fs::File::from(next));
            }
            let leaf = segments[segments.len() - 1];
            let parent = dir_fd.as_ref().unwrap_or(&self.snapshot_root_fd);
            let fd = openat(
                parent,
                leaf,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| format!("failed opening snapshot {}: {e}", snapshot_path.display()))?;
            let file = fs::File::from(fd);
            let meta = file.metadata().map_err(|e| {
                format!("failed statting snapshot {}: {e}", snapshot_path.display())
            })?;
            if !meta.is_file() {
                return Err(format!(
                    "snapshot path {} is not a regular file",
                    snapshot_path.display()
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let full = self.engine_tmp_canon.join(rel);
            let meta = fs::symlink_metadata(&full)
                .map_err(|e| format!("failed inspecting snapshot {}: {e}", full.display()))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!("snapshot {} is not a regular file", full.display()));
            }
            fs::File::open(&full)
                .map_err(|e| format!("failed opening snapshot {}: {e}", full.display()))
        }
    }

    async fn exchange(
        &mut self,
        expected_op: &str,
        request: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> std::result::Result<Value, StageExchangeError> {
        if self.poisoned {
            return Err(StageExchangeError::transport(
                false,
                "stage session was poisoned by a prior interrupted call",
            ));
        }
        // B2: Reject unsolicited buffered or readable stdout output BEFORE
        // dispatching the next request so duplicate frames never slip into
        // subsequent operations (especially `finish`).
        if self.has_unsolicited_stdout() {
            self.poisoned = true;
            return Err(StageExchangeError::transport(
                false,
                "stage-session protocol desync: unsolicited output or EOF on stdout before dispatch",
            ));
        }
        if self.control_has_pending_event() {
            #[cfg(unix)]
            if let Some(reader) = self.control_reader.as_mut() {
                let bound = deadline.min(Instant::now() + Duration::from_millis(150));
                if let Ok(SupervisorEvent::Cleaned {
                    confirmed,
                    exit_code,
                    ..
                }) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(()),
                    _ = tokio::time::sleep_until(bound) => Err(()),
                    ev = read_supervisor_event(reader) => Ok(ev),
                } {
                    self.supervisor_cleaned = Some(confirmed);
                    if exit_code.is_some() {
                        self.leader_exit_code = exit_code;
                    }
                }
            }
            self.poisoned = true;
            return Err(StageExchangeError::transport(
                false,
                "stage-session leader exited before request dispatch",
            ));
        }

        let soft_deadline = deadline
            .checked_sub(Duration::from_secs(10))
            .filter(|d| *d > Instant::now() + Duration::from_secs(1))
            .unwrap_or(deadline);

        // N1: Check pre-existing cancellation/expiry BEFORE touching stdin so
        // pre-dispatch aborts do not falsely claim `export_outcome: "uncertain"`.
        if cancel.is_cancelled() {
            self.poisoned = true;
            return Err(StageExchangeError {
                dispatched: false,
                kind: StageExchangeErrorKind::Cancelled,
            });
        }
        if Instant::now() >= soft_deadline {
            self.poisoned = true;
            return Err(StageExchangeError {
                dispatched: false,
                kind: StageExchangeErrorKind::TimedOut,
            });
        }

        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let mut wire_req = request.clone();
        if let Some(obj) = wire_req.as_object_mut() {
            obj.insert("request_id".into(), json!(req_id));
        }

        let mut payload = serde_json::to_string(&wire_req).map_err(|e| {
            StageExchangeError::transport(
                false,
                format!("failed serializing stage-session request: {e}"),
            )
        })?;
        payload.push('\n');

        // Poison before awaiting so a cancelled/dropped future can never leave
        // a half-exchanged pipe reusable. Cleared only on a valid correlated reply.
        self.poisoned = true;

        let stdin = self.stdin.as_mut().ok_or_else(|| {
            StageExchangeError::transport(false, "stage-session stdin already closed")
        })?;
        let stdout = &mut self.stdout;

        #[cfg(unix)]
        let control_reader = self.control_reader.as_mut();

        let write_attempted = std::sync::atomic::AtomicBool::new(false);

        let line = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(StageExchangeError {
                    dispatched: write_attempted.load(std::sync::atomic::Ordering::Acquire),
                    kind: StageExchangeErrorKind::Cancelled,
                });
            }
            _ = tokio::time::sleep_until(soft_deadline) => {
                return Err(StageExchangeError {
                    dispatched: write_attempted.load(std::sync::atomic::Ordering::Acquire),
                    kind: StageExchangeErrorKind::TimedOut,
                });
            }
            res = async {
                write_attempted.store(true, std::sync::atomic::Ordering::Release);
                stdin.write_all(payload.as_bytes()).await.map_err(|e| {
                    StageExchangeError::transport(
                        true,
                        format!("stage-session stdin write failed: {e}"),
                    )
                })?;
                stdin.flush().await.map_err(|e| {
                    StageExchangeError::transport(
                        true,
                        format!("stage-session stdin flush failed: {e}"),
                    )
                })?;
                stdout.next_line().await
            } => res?,
            ctrl_ev = async {
                #[cfg(unix)]
                {
                    match control_reader {
                        Some(reader) => read_supervisor_event(reader).await,
                        None => SupervisorEvent::Disconnected,
                    }
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<SupervisorEvent>().await
                }
            } => {
                if let SupervisorEvent::Cleaned {
                    confirmed,
                    exit_code,
                    ..
                } = ctrl_ev
                {
                    self.supervisor_cleaned = Some(confirmed);
                    if exit_code.is_some() {
                        self.leader_exit_code = exit_code;
                    }
                }
                // Handle normal `close` race: engine may flush its reply and exit
                // just before stdout is polled. Because `stdout` uses a persistent
                // `BoundedLineReader`, any partial bytes read before cancellation
                // are preserved and drained cleanly within 50ms.
                if let Ok(Ok(final_line)) = tokio::time::timeout(
                    Duration::from_millis(50),
                    stdout.next_line(),
                )
                .await
                {
                    final_line
                } else {
                    return Err(StageExchangeError::transport(
                        write_attempted.load(std::sync::atomic::Ordering::Acquire),
                        "stage-session leader exited before replying",
                    ));
                }
            }
        };

        let mut parsed: Value = serde_json::from_str(line.trim()).map_err(|e| {
            StageExchangeError::transport(true, format!("stage-session emitted invalid JSON: {e}"))
        })?;
        // N2: Strip any engine-supplied `snapshot_image` centrally on EVERY response
        // (including `close` and errors) before local verification.
        if let Some(obj) = parsed.as_object_mut() {
            obj.remove("snapshot_image");
        }
        validate_stage_response_envelope(&parsed, expected_op, Some(req_id))?;
        self.poisoned = false;
        Ok(parsed)
    }

    fn into_pending_cleanup(mut self, graceful: bool) -> PendingStageCleanup {
        self.stdin.take();
        #[cfg(unix)]
        let control_writer = if self.supervisor_cleaned.is_some() {
            self.control_writer.take();
            None
        } else {
            self.control_writer.take()
        };
        #[cfg(unix)]
        let control_reader = self.control_reader.take();
        let supervisor = self.supervisor.take();
        let stderr_task = self.stderr_task.take();
        let session_root = std::mem::take(&mut self.session_root);
        let command_bytes: &'static [u8] = if self.supervisor_cleaned.is_some() {
            b""
        } else if graceful {
            b"graceful\n"
        } else {
            b"terminate\n"
        };
        PendingStageCleanup {
            #[cfg(unix)]
            control_writer,
            #[cfg(unix)]
            control_reader,
            supervisor,
            stderr_task,
            session_root,
            command_bytes,
            command_written: 0,
            write_deadline: None,
            had_control_channel: self.had_control_channel,
            saw_ready: self.saw_ready,
            confirmed_event: self.supervisor_cleaned,
            leader_exit_code: self.leader_exit_code,
            supervisor_reaped: false,
            supervisor_exit_code: None,
            settled: false,
            permanently_uncertain: false,
        }
    }
}

fn validate_stage_response_envelope(
    parsed: &Value,
    expected_op: &str,
    expected_request_id: Option<u64>,
) -> std::result::Result<(), StageExchangeError> {
    let Some(obj) = parsed.as_object() else {
        return Err(StageExchangeError::transport(
            true,
            "stage-session response must be a JSON object",
        ));
    };
    if obj.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(StageExchangeError::transport(
            true,
            "stage-session response missing or unsupported schema_version (expected 1)",
        ));
    }
    let Some(ok) = obj.get("ok").and_then(Value::as_bool) else {
        return Err(StageExchangeError::transport(
            true,
            "stage-session response missing boolean `ok` field",
        ));
    };
    let Some(resp_op) = obj.get("op").and_then(Value::as_str) else {
        return Err(StageExchangeError::transport(
            true,
            "stage-session response missing string `op` field",
        ));
    };
    let op_matches = resp_op == expected_op || (!ok && resp_op == "request");
    if !op_matches {
        return Err(StageExchangeError::transport(
            true,
            format!(
                "stage-session response desync: requested op {expected_op:?}, received op {resp_op:?} (ok={ok})"
            ),
        ));
    }
    // B2: Require exact `request_id` equality on EVERY response to a dispatched
    // Playtime request — including `op: "request"` errors — so delayed
    // uncorrelated errors can never be accepted as replies to `finish` or other ops.
    if let Some(expected_id) = expected_request_id {
        let got_id = obj.get("request_id").and_then(Value::as_u64);
        if got_id != Some(expected_id) {
            return Err(StageExchangeError::transport(
                true,
                format!(
                    "stage-session response correlation mismatch: expected request_id={expected_id}, got {:?}",
                    obj.get("request_id")
                ),
            ));
        }
    }
    Ok(())
}

fn format_cli_exit_response(
    program: &Path,
    exit_code: Option<i32>,
    stdout_str: String,
    stderr_str: String,
    cleanup_uncertain: bool,
) -> Value {
    let code = exit_code.unwrap_or(-1);
    let parsed_json =
        (!stdout_str.is_empty()).then(|| serde_json::from_str::<Value>(&stdout_str).ok());
    if exit_code == Some(0) {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(true));
        obj.insert("exit_code".into(), json!(0));
        if cleanup_uncertain {
            obj.insert("cleanup_uncertain".into(), json!(true));
        }
        if let Some(Some(parsed)) = parsed_json {
            obj.insert("data".into(), parsed);
        } else if !stdout_str.is_empty() {
            obj.insert("stdout".into(), json!(stdout_str));
        }
        if !stderr_str.is_empty() {
            obj.insert("stderr".into(), json!(stderr_str));
        }
        Value::Object(obj)
    } else {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(false));
        obj.insert("exit_code".into(), json!(code));
        if cleanup_uncertain {
            obj.insert("cleanup_uncertain".into(), json!(true));
        }
        let parsed_err_json = parsed_json.flatten().or_else(|| {
            (!stderr_str.is_empty())
                .then(|| serde_json::from_str::<Value>(&stderr_str).ok())
                .flatten()
        });
        let structured_msg = parsed_err_json
            .as_ref()
            .and_then(extract_structured_cli_error);
        if let Some(parsed) = parsed_err_json {
            obj.insert("data".into(), parsed);
        } else if !stdout_str.is_empty() {
            obj.insert("stdout".into(), json!(stdout_str));
        }
        let raw_err = if let Some(msg) = structured_msg {
            msg
        } else if !stderr_str.is_empty() {
            stderr_str.clone()
        } else if !stdout_str.is_empty() {
            stdout_str.clone()
        } else {
            format!("{} exited with status {code}", program.display())
        };
        let friendly_err = if raw_err.contains("control socket I/O failed")
            && (raw_err.contains("Connection refused")
                || raw_err.contains("No such file or directory"))
        {
            format!("Space Wars app is not running ({raw_err})")
        } else {
            raw_err
        };
        obj.insert("error".into(), json!(friendly_err));
        if !stderr_str.is_empty() && obj.get("data").is_none() {
            obj.insert("stderr".into(), json!(stderr_str));
        }
        Value::Object(obj)
    }
}

#[cfg(not(target_os = "linux"))]
async fn run_cli_command_os_non_linux(
    program: &Path,
    args: &[OsString],
    deadline: Instant,
    cancel: CancellationToken,
) -> Value {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.kill_on_drop(true).process_group(0);
    #[cfg(not(unix))]
    cmd.kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return json!({
                "ok": false,
                "error": format!("failed to spawn {}: {err}", program.display()),
            });
        }
    };
    #[cfg(unix)]
    let pgid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw);
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut out) = stdout {
            let _ = out
                .take(MAX_STDOUT_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
        }
        buf
    });
    let mut stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut err) = stderr {
            let _ = err
                .take(MAX_STDERR_BYTES as u64)
                .read_to_end(&mut buf)
                .await;
        }
        buf
    });

    let soft_deadline = deadline
        .checked_sub(Duration::from_secs(10))
        .filter(|d| *d > Instant::now() + Duration::from_secs(1))
        .unwrap_or(deadline);
    let mut timed_out = false;
    let mut cleanup_uncertain = false;
    let wait_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            cleanup_uncertain = terminate_process_group(
                &mut child,
                #[cfg(unix)]
                pgid,
            )
            .await;
            Err("command cancelled".to_owned())
        }
        _ = tokio::time::sleep_until(soft_deadline) => {
            cleanup_uncertain = terminate_process_group(
                &mut child,
                #[cfg(unix)]
                pgid,
            )
            .await;
            timed_out = true;
            Err("command timed out".to_owned())
        }
        status = child.wait() => status.map_err(|e| format!("wait failed: {e}")),
    };

    let pipe_grace = Duration::from_millis(100);
    let stdout_bytes = match tokio::time::timeout(pipe_grace, &mut stdout_task).await {
        Ok(Ok(bytes)) => bytes,
        _ => {
            stdout_task.abort();
            Vec::new()
        }
    };
    let stderr_bytes = match tokio::time::timeout(pipe_grace, &mut stderr_task).await {
        Ok(Ok(bytes)) => bytes,
        _ => {
            stderr_task.abort();
            Vec::new()
        }
    };
    let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();

    match wait_res {
        Err(err) => {
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(false));
            obj.insert("timed_out".into(), json!(timed_out));
            obj.insert("error".into(), json!(err));
            if cleanup_uncertain {
                obj.insert("cleanup_uncertain".into(), json!(true));
            }
            if !stderr_str.is_empty() {
                obj.insert("stderr".into(), json!(stderr_str));
            }
            Value::Object(obj)
        }
        Ok(status) => format_cli_exit_response(
            program,
            status.code(),
            stdout_str,
            stderr_str,
            cleanup_uncertain,
        ),
    }
}

fn extract_structured_cli_error(val: &Value) -> Option<String> {
    let msg = val.get("message").and_then(Value::as_str)?;
    match val.get("code").and_then(Value::as_str) {
        Some(code) if !code.is_empty() => Some(format!("{code}: {msg}")),
        _ => Some(msg.to_owned()),
    }
}

/// Collects active blockers from a `ClockEventInfo` JSON object (`blocked_by_*`
/// fields that are `true` or non-null) so compact summaries omit the ~10
/// per-event `false`/`null` blocker flags.
fn active_clock_event_blockers(ev: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut blockers = Vec::new();
    for (k, v) in ev {
        let Some(stem) = k.strip_prefix("blocked_by_") else {
            continue;
        };
        match v {
            Value::Bool(true) => blockers.push(stem.to_owned()),
            Value::Bool(false) | Value::Null => {}
            Value::String(s) => blockers.push(format!("{stem}:{s}")),
            other => blockers.push(format!("{stem}:{other}")),
        }
    }
    blockers
}

fn compact_clock_event_item(item: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return item.clone();
    };
    let mut out = serde_json::Map::new();
    for key in [
        "kind",
        "label",
        "effect",
        "trigger",
        "enabled",
        "duration_ticks",
        "cooldown_ticks",
        "automatic_ready_at_tick",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    let blockers = active_clock_event_blockers(obj);
    if !blockers.is_empty() {
        out.insert("blockers".to_owned(), json!(blockers));
    }
    Value::Object(out)
}

/// Shrinks a full `ClockState` JSON (~20-40 KiB) down to ~2-3 KiB so tool
/// output truncation never drops tail fields like `presents`, `reading`,
/// `date_label`, or `can_trigger`. Preserves all active event state while
/// replacing the 26-entry verbose `events` catalog with `events_summary`,
/// stripping `digit_surfaces.{sample,recent}` cell arrays, and omitting null
/// inactive event detail slots.
fn compact_clock_state(state: &mut Value) {
    let Some(obj) = state.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(events)) = obj.remove("events") {
        let total = events.len();
        let mut enabled_count = 0usize;
        let mut disabled = Vec::new();
        let mut blocked = Vec::new();
        for ev in &events {
            let Some(ev_obj) = ev.as_object() else {
                continue;
            };
            let kind = ev_obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if ev_obj.get("enabled").and_then(Value::as_bool) == Some(true) {
                enabled_count += 1;
            } else {
                disabled.push(kind.to_owned());
            }
            let blockers = active_clock_event_blockers(ev_obj);
            if !blockers.is_empty() {
                blocked.push(json!({"kind": kind, "blockers": blockers}));
            }
        }
        obj.insert(
            "events_summary".to_owned(),
            json!({
                "total": total,
                "enabled_count": enabled_count,
                "disabled": disabled,
                "blocked": blocked,
            }),
        );
    }
    if let Some(Value::Object(ds)) = obj.get_mut("digit_surfaces") {
        if let Some(Value::Array(sample)) = ds.remove("sample") {
            ds.insert("sample_count".to_owned(), json!(sample.len()));
        }
        if let Some(Value::Array(recent)) = ds.remove("recent") {
            ds.insert("recent_count".to_owned(), json!(recent.len()));
        }
    }
    // Keep explicit null on event_kind/phase/reading/date_label so idle state
    // stays unambiguous, while pruning the ~20 null inactive event slots.
    obj.retain(|k, v| {
        !v.is_null()
            || matches!(
                k.as_str(),
                "event_kind" | "phase" | "reading" | "date_label"
            )
    });
}

fn compact_clock_state_response(out: &mut Value) {
    if out.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(data) = out.get_mut("data")
    {
        compact_clock_state(data);
    }
}

fn compact_clock_events_response(out: &mut Value) {
    if out.get("ok").and_then(Value::as_bool) == Some(true)
        && let Some(Value::Array(events)) = out.get_mut("data")
    {
        for item in events.iter_mut() {
            *item = compact_clock_event_item(item);
        }
    }
}

fn binary_resolvable(bin: &Path) -> bool {
    if bin.components().count() > 1 {
        return bin.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin).is_file())
}

fn format_cli_preview(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("{arg:?}")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[0..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

#[cfg(unix)]
fn write_atomic_in_dir(dir_fd: &fs::File, filename: &str, bytes: &[u8]) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, renameat, statat, unlinkat};
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\0')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid single-component filename",
        ));
    }
    if let Ok(st) = statat(dir_fd, filename, AtFlags::SYMLINK_NOFOLLOW)
        && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to overwrite symlink {filename}"),
        ));
    }
    let nonce = playtime_local::Token::generate()
        .map(|t| t.expose().to_owned())
        .unwrap_or_else(|_| format!("{}", std::process::id()));
    let tmp_name = format!(".{filename}.{nonce}.tmp");
    let tmp_fd = openat(
        dir_fd,
        &tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(std::io::Error::from)?;
    let mut file = fs::File::from(tmp_fd);
    if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = unlinkat(dir_fd, &tmp_name, AtFlags::empty());
        return Err(err);
    }
    drop(file);
    if let Err(err) = renameat(dir_fd, &tmp_name, dir_fd, filename).map_err(std::io::Error::from) {
        let _ = unlinkat(dir_fd, &tmp_name, AtFlags::empty());
        return Err(err);
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, openat};
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))?;
        let dir_fd = openat(
            rustix::fs::CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let dir_file = fs::File::from(dir_fd);
        write_atomic_in_dir(&dir_file, filename, bytes)
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to overwrite symlink {}", path.display()),
            ));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| std::borrow::Cow::Borrowed("file"));
        let nonce = playtime_local::Token::generate()
            .map(|t| t.expose().to_owned())
            .unwrap_or_else(|_| format!("{}", std::process::id()));
        let tmp = parent.join(format!(".{stem}.{nonce}.tmp"));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;
    use playtime_core::{CommonLimits, RunMode, Sha256Digest, StopReason};
    use playtime_engine::{
        ModelResponse, ToolPolicy,
        chat::ConversationConfig,
        compaction::CompactionSettings,
        execution::{ExecutionConfig, ToolProfile},
    };
    use playtime_harness::Session;
    use std::collections::VecDeque;
    use std::time::Duration;

    struct ScriptedModel {
        replies: VecDeque<ModelResponse>,
    }

    #[async_trait::async_trait]
    impl Effects for ScriptedModel {
        async fn execute(
            &mut self,
            effect: &Effect,
            _deadline: Instant,
            _cancel: CancellationToken,
            _chunks: mpsc::Sender<Value>,
        ) -> Outcome {
            let EffectKind::Model(_) = &effect.kind else {
                return Outcome::Failed("unexpected non-model effect".into());
            };
            let response = self.replies.pop_front().expect("scripted reply");
            let finish = if response.message["tool_calls"]
                .as_array()
                .is_some_and(|c| !c.is_empty())
            {
                "tool_calls"
            } else {
                "stop"
            };
            Outcome::ModelCompleted {
                response,
                finish_reason: finish.into(),
            }
        }
        async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
            vec![]
        }
    }

    #[test]
    fn toggling_authority_flags_preserves_binding_and_fingerprint() {
        let notes = PathBuf::from("/tmp/spacewars-test/spacewars-notes.md");
        let target = SpacewarsTarget::Live {
            socket: PathBuf::from("/tmp/spacewars-control.sock"),
            training_remote: Some("framework.local:7878".into()),
            spacewars_cli: PathBuf::from("spacewars-cli"),
            engine_agent: PathBuf::from("engine-agent"),
            engine_client: PathBuf::from("engine-client"),
            film_dir: None,
        };
        let ws00 = SpacewarsWorkspace::open(target.clone(), false, false, notes.clone()).unwrap();
        let ws10 = SpacewarsWorkspace::open(target.clone(), true, false, notes.clone()).unwrap();
        let ws01 = SpacewarsWorkspace::open(target.clone(), false, true, notes.clone()).unwrap();
        let ws11 = SpacewarsWorkspace::open(target, true, true, notes).unwrap();

        for other in [&ws10, &ws01, &ws11] {
            assert_eq!(ws00.binding(), other.binding());
            assert_eq!(ws00.inventory(), other.inventory());
        }
    }

    #[tokio::test]
    async fn simulated_spacewars_gates_both_mutation_categories_independently() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-unit-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("spacewars-notes.md");
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        // Both gates default OFF: both categories return pending_confirmation.
        let mut ws =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, false, false, notes.clone())
                .unwrap();

        let Outcome::Tool(app_gated) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_clock_trigger".into(),
                    arguments: json!({"event": "duck"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(app_gated["ok"], false);
        assert_eq!(app_gated["pending_confirmation"], true);
        assert_eq!(app_gated["category"], "app_control");
        assert_eq!(app_gated["reason"], "app_control_disabled");
        assert_eq!(app_gated["cli_program"], "spacewars-cli");

        let Outcome::Tool(train_gated) = ws
            .execute_tool(
                &ToolRequest {
                    name: "training_queue_move".into(),
                    arguments: json!({"id": 20, "direction": "up", "steps": 2}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(train_gated["ok"], false);
        assert_eq!(train_gated["pending_confirmation"], true);
        assert_eq!(train_gated["category"], "training_mutation");
        assert_eq!(
            train_gated["reason"],
            "training_mutation_requires_confirmation"
        );
        assert_eq!(train_gated["cli_program"], "engine-agent");

        // Capture screenshot before triggering an event.
        let Outcome::ToolWithImages {
            result: shot1_meta,
            images: shot1_imgs,
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_screenshot".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected screenshot ToolWithImages");
        };
        assert_eq!(shot1_meta["ok"], true);
        assert_eq!(shot1_imgs.len(), 1);
        assert!(
            dir.join("tool-images")
                .join(format!("{}.png", shot1_imgs[0].sha256))
                .is_file()
        );

        // Enable ONLY app control: Clock trigger executes, training still gated.
        let mut ws_app =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, true, false, notes.clone())
                .unwrap();
        let Outcome::Tool(trig) = ws_app
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_clock_trigger".into(),
                    arguments: json!({"event": "duck"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(trig["ok"], true);
        assert_eq!(trig["triggered"], "duck");

        let Outcome::ToolWithImages {
            images: shot2_imgs, ..
        } = ws_app
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_screenshot".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected screenshot ToolWithImages");
        };
        assert_ne!(shot1_imgs[0].sha256, shot2_imgs[0].sha256);

        let Outcome::Tool(still_gated) = ws_app
            .execute_tool(
                &ToolRequest {
                    name: "training_queue_schedule".into(),
                    arguments: json!({"slots": 3, "mode": "equal"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(still_gated["pending_confirmation"], true);

        // Enable ONLY training mutations: queue schedule & enqueue execute, app stays gated.
        let mut ws_train =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, false, true, notes.clone())
                .unwrap();
        let Outcome::Tool(enq) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "training_queue_enqueue".into(),
                    arguments: json!({"kind": "train", "recipe_or_run": "duck-clock", "name": "duck-v20", "generations": 3000}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(enq["ok"], true);
        assert_eq!(enq["name"], "duck-v20");

        let Outcome::Tool(app_still_gated) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_host_pause".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(app_still_gated["pending_confirmation"], true);

        let Outcome::Tool(scenarios) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_host_scenarios".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(scenarios["ok"], true);
        assert!(
            scenarios["scenarios"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["id"] == "clock" && s["supports_clock_controls"] == true)
        );

        let Outcome::Tool(launch_gated) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_host_launch".into(),
                    arguments: json!({"scenario": "clock"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(launch_gated["pending_confirmation"], true);
        assert_eq!(
            launch_gated["display_command"],
            "spacewars-cli host launch --json -- clock"
        );

        let Outcome::Tool(train_view_gated) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_host_training".into(),
                    arguments: json!({"view": "split", "run": "live"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(train_view_gated["pending_confirmation"], true);
        assert_eq!(
            train_view_gated["display_command"],
            "spacewars-cli host training --json --view split --run live"
        );

        // Notes round-trip & size cap
        let Outcome::Tool(wr) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "update_notes".into(),
                    arguments: json!({"content": "# Space Wars Notes\n- Contra running cleanly."}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(wr["ok"], true);
        let Outcome::Tool(rd) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "read_notes".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(rd["ok"], true);
        assert!(rd["content"].as_str().unwrap().contains("Contra"));

        // New read-only remote run catalog, inspect, and analyze tools work in sim mode.
        let Outcome::Tool(runs) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "training_runs_list".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(runs["ok"], true);
        assert_eq!(runs["data"]["runs"].as_array().unwrap().len(), 5);

        let Outcome::Tool(insp) = ws_train
            .execute_tool(
                &ToolRequest {
                    name: "training_run_inspect".into(),
                    arguments: json!({"run": "smb-v1", "last": 5}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(insp["ok"], true);
        assert_eq!(insp["data"]["label"], "smb-v1");
        assert_eq!(insp["data"]["current_case_mix"], json!(["smb-1-2"]));

        assert_eq!(
            extract_structured_cli_error(&json!({
                "schema_version": 1,
                "code": "control-unavailable",
                "message": "Clock controls require an active Clock scenario"
            }))
            .as_deref(),
            Some("control-unavailable: Clock controls require an active Clock scenario")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_clock_state_shrinks_bulky_payload_and_preserves_tail_fields() {
        let bulky_events: Vec<Value> = CLOCK_EVENTS
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                json!({
                    "kind": kind,
                    "label": format!("Event {kind}"),
                    "effect": "Animated clock effect",
                    "trigger": "automatic",
                    "duration_ticks": 1200,
                    "cooldown_ticks": 600,
                    "enabled": i != 0,
                    "blocked_by_player": false,
                    "blocked_by_duck": false,
                    "blocked_by_crow": false,
                    "blocked_by_tanks": i == 3,
                    "blocked_by_spider": false,
                    "blocked_by_chess": false,
                    "blocked_by_life": false,
                    "blocked_by_sheep": false,
                    "blocked_by_calendar": Value::Null,
                    "blocked_by_arena": if i == 3 { json!("busy") } else { Value::Null },
                    "blocked_by_unknown_time": false,
                    "automatic_ready_at_tick": 0,
                })
            })
            .collect();
        let sample_cells: Vec<Value> = (0..48)
            .map(|i| json!({"id": i, "slot": i % 4, "x": i * 2, "y": 10}))
            .collect();
        let recent_changes: Vec<Value> = (0..64)
            .map(|i| json!({"tick": 1000 + i, "id": i, "kind": "spawned"}))
            .collect();
        let mut resp = json!({
            "ok": true,
            "exit_code": 0,
            "data": {
                "schema_version": 43,
                "scenario_revision": 4,
                "paused": false,
                "lifecycle": "active",
                "event_kind": "santa",
                "phase": "delivering",
                "event_id": 12,
                "phase_tick": 210,
                "simulation_tick": 9800,
                "events": bulky_events,
                "digit_surfaces": {
                    "accounting": {"live": 48, "spawned": 120},
                    "sources": [{"source": "digits", "count": 48}],
                    "sample": sample_cells,
                    "recent": recent_changes,
                    "limits": {"sample": 48, "recent": 64},
                },
                "meltdown": Value::Null,
                "duck": Value::Null,
                "tanks": Value::Null,
                "presents": {"total": 4, "wrapped": 4, "opened": 0, "unwrap_ready": false},
                "reading": [15, 11, 20],
                "date_label": "Sun Dec 27",
                "can_trigger": false,
            }
        });
        let raw_len = serde_json::to_string(&resp).unwrap().len();
        assert!(raw_len > 10_000, "fixture should start bulky: {raw_len}");

        compact_clock_state_response(&mut resp);
        let compact_len = serde_json::to_string(&resp).unwrap().len();
        assert!(
            compact_len < 2048,
            "compacted ClockState should be well under 2 KiB, got {compact_len}"
        );
        let data = &resp["data"];
        assert_eq!(data["lifecycle"], "active");
        assert_eq!(data["event_kind"], "santa");
        assert_eq!(data["phase"], "delivering");
        assert_eq!(data["presents"]["total"], 4);
        assert_eq!(data["reading"], json!([15, 11, 20]));
        assert_eq!(data["date_label"], "Sun Dec 27");
        assert_eq!(data["can_trigger"], false);
        assert!(data.get("events").is_none());
        assert_eq!(data["events_summary"]["total"], CLOCK_EVENTS.len());
        assert_eq!(
            data["events_summary"]["enabled_count"],
            CLOCK_EVENTS.len() - 1
        );
        assert_eq!(data["events_summary"]["disabled"], json!(["falling"]));
        assert_eq!(
            data["events_summary"]["blocked"],
            json!([{"kind": "duck", "blockers": ["arena:busy", "tanks"]}])
        );
        assert_eq!(data["digit_surfaces"]["sample_count"], 48);
        assert_eq!(data["digit_surfaces"]["recent_count"], 64);
        assert!(data["digit_surfaces"].get("sample").is_none());
        assert!(data["digit_surfaces"].get("recent").is_none());
        assert!(data.get("meltdown").is_none());

        let mut ev_resp = json!({
            "ok": true,
            "exit_code": 0,
            "data": [
                {
                    "kind": "santa",
                    "label": "Santa",
                    "effect": "Delivers presents",
                    "trigger": "automatic",
                    "enabled": true,
                    "duration_ticks": 1200,
                    "cooldown_ticks": 600,
                    "automatic_ready_at_tick": 0,
                    "blocked_by_player": false,
                    "blocked_by_tanks": true,
                    "blocked_by_calendar": Value::Null,
                }
            ]
        });
        compact_clock_events_response(&mut ev_resp);
        assert_eq!(ev_resp["data"][0]["kind"], "santa");
        assert_eq!(ev_resp["data"][0]["blockers"], json!(["tanks"]));
        assert!(ev_resp["data"][0].get("blocked_by_player").is_none());
    }

    #[tokio::test]
    async fn full_harness_turn_runs_screenshot_and_queue_inspection() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-turn-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        playtime_local::PrivateDirectory::open(&dir, true).unwrap();
        let session_dir = dir.join("session");
        playtime_local::PrivateDirectory::open(&session_dir, true).unwrap();
        let notes = dir.join("spacewars-notes.md");
        let ws = SpacewarsWorkspace::open(SpacewarsTarget::Simulated, false, false, notes).unwrap();
        let cfg = ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("0".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("1".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.spacewars_instructions(),
            inventory: ws.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::SpacewarsV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 1042,
                limits: CommonLimits {
                    wall_seconds: 60.try_into().unwrap(),
                    generated_tokens: 4096.try_into().unwrap(),
                    tokens_per_call: 1024.try_into().unwrap(),
                    context_tokens: 65536.try_into().unwrap(),
                    model_seconds: 30.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 16384.try_into().unwrap(),
                    log_bytes: (1024 * 1024).try_into().unwrap(),
                },
                workshop: None,
                scratchpad: false,
            },
            compaction: CompactionSettings {
                allow_finish_run: false,
                summary_tokens: 512.try_into().unwrap(),
                ..Default::default()
            },
        };
        let session = Session::create(&session_dir, cfg).unwrap();
        let model = ScriptedModel {
            replies: VecDeque::from([
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"function": {"name": "training_queue_list", "arguments": {}}},
                            {"function": {"name": "spacewars_screenshot", "arguments": {}}}
                        ]
                    }),
                    done: true,
                    prompt_tokens: Some(400),
                    generated_tokens: Some(32),
                },
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "Clock is idle and 4 training jobs are queued in priority mode."
                    }),
                    done: true,
                    prompt_tokens: Some(720),
                    generated_tokens: Some(20),
                },
            ]),
        };
        let effects = Arc::new(Mutex::new(SpacewarsEffects {
            inner: model,
            workspace: Arc::new(Mutex::new(ws)),
        }));
        let (tx, mut rx) = runtime::events();
        let done = runtime::run_turn(
            session,
            "Check training and look at the screen.".into(),
            effects,
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        while rx.try_recv().is_ok() {}
        assert_eq!(done.result.reason, StopReason::AgentFinished);
        assert!(done.session.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn simulated_scene_director_tools_gate_and_choreograph_end_to_end() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-scene-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("spacewars-notes.md");
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        // Read-only mode: scene_state works; scene_direct / scene_brain / scene_clear queue Confirm & Run.
        let mut ws_ro =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, false, false, notes.clone())
                .unwrap();
        let Outcome::Tool(st) = ws_ro
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_state".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected scene state");
        };
        assert_eq!(st["ok"], true);
        assert_eq!(st["data"]["scenario"], "clock");

        let Outcome::Tool(gated) = ws_ro
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_direct".into(),
                    arguments: json!({
                        "actor": "clock.duck",
                        "directive": "go_to",
                        "target": "point(12,-33)",
                        "ttl_ms": 6000,
                        "weapons_free": false
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected gated direct");
        };
        assert_eq!(gated["pending_confirmation"], true);
        assert_eq!(gated["category"], "app_control");
        assert_eq!(
            gated["display_command"],
            "spacewars-cli scene direct --json --ttl 6000ms --weapons-hold -- clock.duck go_to point(12,-33)"
        );

        // Armed mode: trigger duck -> swap brain -> direct -> wait(lease_id + arrived) -> clear.
        let mut ws =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, true, false, notes).unwrap();
        let _ = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_clock_trigger".into(),
                    arguments: json!({"event": "duck"}),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(swap) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_brain".into(),
                    arguments: json!({"actor": "clock.duck", "brain": "duck-champion"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected scene brain");
        };
        assert_eq!(swap["ok"], true);
        assert_eq!(swap["data"]["controller"], "c3");
        assert_eq!(swap["data"]["brain"], "duck-champion");

        let Outcome::Tool(dir_res) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_direct".into(),
                    arguments: json!({
                        "actor": "clock.duck",
                        "directive": "dwell",
                        "target": "digit(2)",
                        "ttl_ms": 8000
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected scene direct");
        };
        assert_eq!(dir_res["ok"], true);
        let lease_id = dir_res["data"]["lease"]["lease_id"].as_u64().unwrap();
        assert_eq!(lease_id, 1);

        let Outcome::Tool(wait_res) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_wait".into(),
                    arguments: json!({
                        "actor": "clock.duck",
                        "lease_id": lease_id,
                        "lease_status": "arrived",
                        "timeout_secs": 5
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected scene wait");
        };
        assert_eq!(wait_res["ok"], true);
        assert_eq!(wait_res["data"]["actors"][0]["lease"]["status"], "arrived");

        let Outcome::Tool(clear_res) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_clear".into(),
                    arguments: json!({"actor": "clock.duck"}),
                },
                deadline,
                cancel,
            )
            .await
        else {
            panic!("expected scene clear");
        };
        assert_eq!(clear_res["ok"], true);
        assert_eq!(clear_res["data"]["cleared"], json!(["clock.duck"]));
        assert!(clear_res["data"]["state"]["actors"][0]["lease"].is_null());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stage_director_cli_builders_sim_say_and_film_play_passthrough() {
        use std::os::unix::fs::PermissionsExt;

        // 1. CLI arg building for #1219 Clock trigger, Direct, and Say options.
        let (trig_cli, _) = build_app_mutation_cli(
            "spacewars_clock_trigger",
            &json!({"event": "duck", "flat_stage": true, "entry_side": "left"}),
        )
        .unwrap();
        assert!(trig_cli.contains(&"--flat-stage".to_owned()));
        assert!(trig_cli.windows(2).any(|w| w == ["--entry-side", "left"]));

        let (crow_cli, _) = build_app_mutation_cli(
            "spacewars_clock_trigger",
            &json!({"event": "crow", "crow_count": 3}),
        )
        .unwrap();
        assert!(crow_cli.windows(2).any(|w| w == ["--crow-count", "3"]));

        let (dir_cli, _) = build_app_mutation_cli(
            "spacewars_scene_direct",
            &json!({
                "actor": "clock.lamp:left",
                "directive": "follow",
                "target": "actor(clock.duck)",
                "face": "floor(-12)",
                "narrow": 0.7,
                "brightness": 1.1
            }),
        )
        .unwrap();
        assert!(dir_cli.windows(2).any(|w| w == ["--face", "floor(-12)"]));
        assert!(dir_cli.windows(2).any(|w| w == ["--narrow", "0.7"]));
        assert!(dir_cli.windows(2).any(|w| w == ["--brightness", "1.1"]));

        let (say_cli, _) = build_app_mutation_cli(
            "spacewars_scene_say",
            &json!({"actor": "clock.duck", "text": "Quack!", "style": "shout", "ttl_ms": 2500}),
        )
        .unwrap();
        assert_eq!(
            say_cli,
            vec![
                "scene",
                "say",
                "--json",
                "--ttl",
                "2500ms",
                "--style",
                "shout",
                "--",
                "clock.duck",
                "Quack!",
            ]
        );

        let (clear_say_cli, _) = build_app_mutation_cli(
            "spacewars_scene_say",
            &json!({"actor": "clock.duck", "clear": true}),
        )
        .unwrap();
        assert!(clear_say_cli.contains(&"--clear".to_owned()));

        // 2. Simulated spacewars_scene_say + spacewars_film_play.
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-stage-test-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("notes.md");
        let mut sim_ws =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, true, false, notes.clone())
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let cancel = CancellationToken::new();

        let _ = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_clock_trigger".into(),
                    arguments: json!({"event": "duck"}),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(say_res) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_say".into(),
                    arguments: json!({"actor": "clock.duck", "text": "Showtime!", "style": "speech"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected say tool outcome");
        };
        assert_eq!(say_res["ok"], true);
        assert_eq!(say_res["data"]["state"]["actors"][0]["saying"], "Showtime!");

        let Outcome::Tool(sim_film) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_film_play".into(),
                    arguments: json!({
                        "script": {
                            "title": "Sim Show",
                            "beats": [{"type": "hold", "seconds": 1.0}]
                        },
                        "fps": 30
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected film tool outcome");
        };
        assert_eq!(sim_film["ok"], true);
        assert_eq!(sim_film["authoritative"], false);
        assert_eq!(sim_film["data"]["title"], "Sim Show");
        assert!(sim_film["data"]["output_path"].is_null());

        // N5 regression: simulated co-staging duck + 3 crows, speech expiry, and absent actor rejection.
        let _ = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_clock_trigger".into(),
                    arguments: json!({"event": "crow", "crow_count": 3}),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(st) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_state".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected scene state");
        };
        let ids: Vec<&str> = st["data"]["actors"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["id"].as_str())
            .collect();
        assert!(ids.contains(&"clock.duck"), "duck must remain co-staged");
        assert!(ids.contains(&"clock.crow:0"));
        assert!(ids.contains(&"clock.crow:2"));

        let Outcome::Tool(missing_say) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_say".into(),
                    arguments: json!({"actor": "clock.tank:0", "text": "Ghost!"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected say result");
        };
        assert_eq!(missing_say["ok"], false);

        let _ = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_say".into(),
                    arguments: json!({"actor": "clock.duck", "text": "Brief!", "ttl_ms": 300}),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(after_wait) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_wait".into(),
                    arguments: json!({"actor": "clock.duck", "ticks": 60}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected scene wait");
        };
        assert!(
            after_wait["data"]["actors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["id"] == "clock.duck")
                .unwrap()["saying"]
                .is_null(),
            "300ms speech bubble must expire after 60 simulated ticks"
        );

        // B1 regression: private 0600 permissions + check_ready with engine-client-only (N2).
        let priv_script = dir.join("priv-test.json");
        {
            let mut guard = write_private_temp_script(&priv_script, b"{\"ok\":true}").unwrap();
            let mode = fs::metadata(&priv_script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "temp cue sheet must have mode 0600");
            guard.cleanup_now().unwrap();
        }
        assert!(!priv_script.exists());

        // 3. Live check_ready (engine-client alone) + missing film_dir guard (no spawn required).
        // Supervised live `spacewars_film_play` & generic CLI timeout/grandchild tests
        // live in `tests/spacewars_stage_session.rs` where Cargo always builds
        // `CARGO_BIN_EXE_playtime-stage-supervisor`.
        let fake_client = dir.join("fake-engine-client.sh");
        fs::write(&fake_client, "#!/usr/bin/env bash\nexit 0\n").unwrap();
        fs::set_permissions(&fake_client, fs::Permissions::from_mode(0o755)).unwrap();

        let film_dir = dir.join("films");
        let live_target = SpacewarsTarget::Live {
            socket: dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: dir.join("missing-spacewars-cli"),
            engine_agent: dir.join("missing-engine-agent"),
            engine_client: fake_client.clone(),
            film_dir: Some(film_dir.clone()),
        };
        let mut live_ws =
            SpacewarsWorkspace::open(live_target, false, false, notes.clone()).unwrap();
        // N2: engine-client-only installation passes readiness check.
        live_ws
            .check_ready(deadline, cancel.clone())
            .await
            .expect("engine-client alone must satisfy check_ready");

        // N6 regression: non-UTF-8 film_dir never panics tool_status serialization.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8_dir = PathBuf::from(OsString::from_vec(b"/tmp/films-\xff".to_vec()));
            let non_utf8_target = SpacewarsTarget::Live {
                socket: dir.join("unused.sock"),
                training_remote: None,
                spacewars_cli: dir.join("missing-spacewars-cli"),
                engine_agent: dir.join("missing-engine-agent"),
                engine_client: fake_client.clone(),
                film_dir: Some(non_utf8_dir),
            };
            let mut non_utf8_ws =
                SpacewarsWorkspace::open(non_utf8_target, false, false, notes.clone()).unwrap();
            let Outcome::Tool(status_res) = non_utf8_ws
                .execute_tool(
                    &ToolRequest {
                        name: "spacewars_status".into(),
                        arguments: json!({}),
                    },
                    deadline,
                    cancel.clone(),
                )
                .await
            else {
                panic!("expected status outcome");
            };
            assert!(status_res["film_dir"].is_string());
        }

        // Missing film_dir must fail cleanly without spawning engine-client.
        let no_dir_target = SpacewarsTarget::Live {
            socket: dir.join("unused.sock"),
            training_remote: None,
            spacewars_cli: PathBuf::from("spacewars-cli"),
            engine_agent: PathBuf::from("engine-agent"),
            engine_client: fake_client,
            film_dir: None,
        };
        let mut no_dir_ws = SpacewarsWorkspace::open(no_dir_target, false, false, notes).unwrap();
        let Outcome::Tool(err_res) = no_dir_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_film_play".into(),
                    arguments: json!({
                        "script": {"title": "No Dir", "beats": [{"type": "hold", "seconds": 1.0}]}
                    }),
                },
                deadline,
                cancel,
            )
            .await
        else {
            panic!("expected missing film_dir error");
        };
        assert_eq!(err_res["ok"], false);
        assert!(
            err_res["error"]
                .as_str()
                .unwrap()
                .contains("SPACEWARS_FILM_DIR")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live Space Wars control socket (SPACEWARS_CONTROL_SOCKET + SPACEWARS_CLI_BIN)"]
    async fn live_scene_director_choreography_e2e_against_engine_client() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-live-e2e-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("spacewars-notes.md");
        let target = SpacewarsTarget::live(None, None, None, None, None, None);
        let mut ws = SpacewarsWorkspace::open(target, true, false, notes).unwrap();
        async fn call(ws: &mut SpacewarsWorkspace, name: &str, arguments: Value) -> Value {
            let req = ToolRequest {
                name: name.into(),
                arguments,
            };
            let deadline = Instant::now() + Duration::from_secs(30);
            let Outcome::Tool(val) = ws
                .execute_tool(&req, deadline, CancellationToken::new())
                .await
            else {
                panic!("expected Tool outcome for {name}");
            };
            assert_eq!(val["ok"], true, "tool {name} failed: {val}");
            val
        }

        // 1. Inspect Clock scene, trigger duck, dwell until lease_id arrives, clear.
        let st = call(&mut ws, "spacewars_scene_state", json!({})).await;
        assert_eq!(st["data"]["scenario"], "clock");
        let _ = call(&mut ws, "spacewars_clock_trigger", json!({"event": "duck"})).await;
        let _ = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"actor": "clock.duck", "posture": "grounded", "timeout_secs": 15}),
        )
        .await;
        let dwell = call(
            &mut ws,
            "spacewars_scene_direct",
            json!({"actor": "clock.duck", "directive": "dwell", "target": "self", "ttl_ms": 10000}),
        )
        .await;
        let lease_id = dwell["data"]["lease"]["lease_id"].as_u64().unwrap();
        assert!(lease_id >= 1);
        let arrived = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"actor": "clock.duck", "lease_id": lease_id, "lease_status": "arrived", "timeout_secs": 15}),
        )
        .await;
        assert_eq!(
            arrived["data"]["actors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["id"] == "clock.duck")
                .unwrap()["lease"]["status"],
            "arrived"
        );
        let _ = call(
            &mut ws,
            "spacewars_scene_clear",
            json!({"actor": "clock.duck"}),
        )
        .await;

        // 2. Launch Space-Wars, test discrete ship -> on-foot -> board_ship choreography.
        let _ = call(
            &mut ws,
            "spacewars_host_launch",
            json!({"scenario": "spacewars", "timeout_secs": 15}),
        )
        .await;
        let sw = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"scenario": "spacewars", "actor": "spacewars.ship:0", "timeout_secs": 15}),
        )
        .await;
        assert!(
            !sw["data"]["spacewars"]["planets"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let exit_res = call(
            &mut ws,
            "spacewars_scene_direct",
            json!({"actor": "spacewars.ship:0", "directive": "exit_ship", "ttl_ms": 8000}),
        )
        .await;
        let exit_id = exit_res["data"]["lease"]["lease_id"].as_u64().unwrap();
        let _ = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"actor": "spacewars.ship:0", "lease_id": exit_id, "lease_status": "arrived", "timeout_secs": 10}),
        )
        .await;
        let _ = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"actor": "spacewars.pilot:0", "posture": "grounded", "timeout_secs": 10}),
        )
        .await;

        let board_res = call(
            &mut ws,
            "spacewars_scene_direct",
            json!({"actor": "spacewars.pilot:0", "directive": "board_ship", "ttl_ms": 8000}),
        )
        .await;
        let board_id = board_res["data"]["lease"]["lease_id"].as_u64().unwrap();
        let _ = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"actor": "spacewars.pilot:0", "lease_id": board_id, "lease_status": "arrived", "timeout_secs": 10}),
        )
        .await;

        // 3. Launch spacewars-terrain-combat and verify bot-seat direction + clear.
        let _ = call(
            &mut ws,
            "spacewars_host_launch",
            json!({"scenario": "spacewars-terrain-combat", "timeout_secs": 15}),
        )
        .await;
        let _ = call(
            &mut ws,
            "spacewars_scene_wait",
            json!({"scenario": "spacewars-terrain-combat", "actor": "spacewars.ship:1", "timeout_secs": 15}),
        )
        .await;
        let hold_res = call(
            &mut ws,
            "spacewars_scene_direct",
            json!({"actor": "spacewars.ship:1", "directive": "hold", "ttl_ms": 5000}),
        )
        .await;
        assert_ne!(hold_res["data"]["lease"]["status"], "human_override");
        let _ = call(&mut ws, "spacewars_scene_clear", json!({})).await;

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn simulated_stage_session_supports_step_bookmark_rewind_snapshots_and_close() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-sim-stage-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("spacewars-notes.md");
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        let mut ws =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, true, false, notes).unwrap();

        let Outcome::Tool(schema) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"get_schema": true}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool schema outcome");
        };
        assert_eq!(schema["ok"], true);
        assert_eq!(schema["source"], "simulated");
        assert!(schema["data"]["playtime_constraints"].is_object());

        let Outcome::ToolWithImages {
            result: started,
            images: start_imgs,
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "start", "title": "Sim Show", "snapshot": true}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected ToolWithImages on simulated start(snapshot=true)");
        };
        assert_eq!(started["ok"], true);
        assert_eq!(started["sim_tick"], 0);
        // N5: stage scene reports stage tick 0 rather than live-app tick 240.
        assert_eq!(started["scene"]["tick"], 0);
        assert_eq!(start_imgs.len(), 1);
        assert_eq!(start_imgs[0].media_type, "image/png");
        let frozen_digest = start_imgs[0].sha256.clone();
        let frozen_event = started["scene"]["clock"]["event"].clone();

        // N5: mutating the separate simulated live application MUST NOT affect the
        // frozen stage session's scene state or PNG snapshot digest.
        let Outcome::Tool(live_trig) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_clock_trigger".into(),
                    arguments: json!({"event": "duck"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on live clock trigger");
        };
        assert_eq!(live_trig["ok"], true);
        let Outcome::ToolWithImages {
            result: snap_after_app,
            images: snap_after_imgs,
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "snapshot"}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected ToolWithImages on frozen snapshot");
        };
        assert_eq!(snap_after_app["sim_tick"], 0);
        assert_eq!(snap_after_app["scene"]["clock"]["event"], frozen_event);
        assert_eq!(
            snap_after_imgs[0].sha256, frozen_digest,
            "N5: unrelated simulated live-app mutation must not alter frozen stage snapshot"
        );

        // N5: conditional `until` step uses requested `timeout_seconds` (2.0s => 120 ticks)
        // and defaults to 15.0s (900 ticks), bounded by remaining stage duration.
        let Outcome::Tool(until_2s) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({
                        "request": {
                            "op": "step",
                            "until": {"event_idle": true},
                            "timeout_seconds": 2.0
                        }
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on until step");
        };
        assert_eq!(until_2s["ok"], true);
        assert_eq!(
            until_2s["sim_tick"], 120,
            "2.0s timeout must advance 120 ticks at 60 Hz"
        );
        assert_eq!(until_2s["authoritative"], false);
        assert!(until_2s["condition_matched"].is_null());

        let Outcome::Tool(until_default) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({
                        "request": {
                            "op": "step",
                            "until": {"event_idle": true}
                        }
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on default until step");
        };
        assert_eq!(
            until_default["sim_tick"],
            120 + 900,
            "default until timeout (15.0s) must advance 900 ticks"
        );
        // Rewind back to tick 0 before continuing the rest of the scenario checks.
        let _ = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "rewind", "to_tick": 0}}),
                },
                deadline,
                cancel.clone(),
            )
            .await;

        // N5: multi-beat cue uses engine-valid `"type"` discriminator, advances
        // sim_tick for `hold` beats, and rejects >32 beats, `until: null`, and
        // conflicting/empty selectors.
        let Outcome::Tool(multi_cue) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({
                        "request": {
                            "op": "cue",
                            "beats": [
                                {"type": "hold", "seconds": 0.5},
                                {"type": "caption", "text": "hello"}
                            ]
                        }
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on multi-beat cue");
        };
        assert_eq!(multi_cue["ok"], true);
        assert_eq!(multi_cue["history_len"], 2);
        assert_eq!(multi_cue["sim_tick"], 30, "0.5s hold must advance 30 ticks");

        let Outcome::Tool(bad_until_null) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "step", "until": null}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool rejection on until: null");
        };
        assert_eq!(bad_until_null["ok"], false);

        // N5: unknown StageBeat type and sub-0.05s timeout_seconds are rejected.
        let Outcome::Tool(bad_beat_type) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "cue", "beat": {"type": "bogus"}}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool rejection on unknown beat type");
        };
        assert_eq!(bad_beat_type["ok"], false);

        let Outcome::Tool(bad_small_timeout) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "step", "until": {"event_idle": true}, "timeout_seconds": 0.01}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool rejection on timeout_seconds < 0.05");
        };
        assert_eq!(bad_small_timeout["ok"], false);

        let too_many_beats: Vec<Value> = (0..33)
            .map(|i| json!({"type": "caption", "text": format!("b{i}")}))
            .collect();
        let Outcome::Tool(bad_cue_len) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "cue", "beats": too_many_beats}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool rejection on >32 beats");
        };
        assert_eq!(bad_cue_len["ok"], false);

        let Outcome::Tool(bad_step) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "step", "ticks": 10, "seconds": 1.0}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool rejection on conflicting step selectors");
        };
        assert_eq!(bad_step["ok"], false);

        let Outcome::Tool(bad_rewind) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "rewind"}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool rejection on missing rewind selector");
        };
        assert_eq!(bad_rewind["ok"], false);

        let Outcome::Tool(step1) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "step", "ticks": 60}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on step without snapshot");
        };
        assert_eq!(step1["ok"], true);
        assert_eq!(step1["sim_tick"], 90);
        assert_eq!(step1["scene"]["tick"], 90);

        let Outcome::Tool(bm) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "bookmark", "name": "act1"}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on bookmark");
        };
        assert_eq!(bm["ok"], true);

        let Outcome::Tool(step2) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "step", "ticks": 90}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on step2");
        };
        assert_eq!(step2["sim_tick"], 180);

        let Outcome::ToolWithImages {
            result: rewound,
            images: rw_imgs,
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "rewind", "to_bookmark": "act1", "snapshot": true}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected ToolWithImages on rewind(snapshot=true)");
        };
        assert_eq!(rewound["ok"], true);
        assert_eq!(rewound["rewound_from_tick"], 180);
        assert_eq!(rewound["sim_tick"], 90);
        assert_eq!(rw_imgs.len(), 1);

        // N5: numeric rewind to tick 0 clears instantaneous tick-0 cues AND invalidates bookmarks.
        let Outcome::Tool(rw0) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "rewind", "to_tick": 0}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on numeric rewind to 0");
        };
        assert_eq!(rw0["ok"], true);
        assert_eq!(rw0["sim_tick"], 0);
        assert_eq!(rw0["history_len"], 0);
        let Outcome::Tool(stale_bm) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "rewind", "to_bookmark": "act1"}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool error on discarded bookmark");
        };
        assert_eq!(stale_bm["ok"], false);

        let Outcome::Tool(finished) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "finish"}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool on finish");
        };
        assert_eq!(finished["ok"], true);

        // N5: workspace cleanup clears simulated stage session just like live mode.
        let residuals = ws.cleanup(Instant::now() + Duration::from_secs(2)).await;
        assert!(residuals.is_empty());
        let Outcome::Tool(after_cleanup) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "state"}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool error after cleanup");
        };
        assert_eq!(after_cleanup["ok"], false);

        // Simulated `max_duration_seconds` enforcement: reject direct steps AND
        // complete cue batches that would exceed remaining stage duration BEFORE mutation.
        let Outcome::Tool(short_start) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({
                        "request": {
                            "op": "start",
                            "title": "One Second Stage",
                            "max_duration_seconds": 1.0
                        }
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(short_start["ok"], true);
        let Outcome::Tool(over_step) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "step", "ticks": 61}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(over_step["ok"], false);
        let Outcome::Tool(over_cue) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({
                        "request": {
                            "op": "cue",
                            "beats": [
                                {"type": "hold", "seconds": 0.6},
                                {"type": "hold", "seconds": 0.6}
                            ]
                        }
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(over_cue["ok"], false);
        let Outcome::Tool(still_zero) = ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_stage_session".into(),
                    arguments: json!({"request": {"op": "state"}}),
                },
                deadline,
                cancel,
            )
            .await
        else {
            panic!("expected Tool");
        };
        assert_eq!(
            still_zero["sim_tick"], 0,
            "rejected duration-overflow step/cue must not mutate stage tick"
        );
        assert_eq!(still_zero["history_len"], 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn spacewars_64k_documented_settings_pass_conversation_headroom() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-64k-headroom-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let ws = SpacewarsWorkspace::open(
            SpacewarsTarget::Simulated,
            false,
            false,
            dir.join("notes.md"),
        )
        .unwrap();
        let config = ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("0".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("1".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.spacewars_instructions(),
            inventory: ws.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::SpacewarsV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 1042,
                limits: CommonLimits {
                    wall_seconds: 60.try_into().unwrap(),
                    generated_tokens: 4_096.try_into().unwrap(),
                    tokens_per_call: 2_048.try_into().unwrap(),
                    context_tokens: 65_536.try_into().unwrap(),
                    model_seconds: 30.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 8_192.try_into().unwrap(),
                    log_bytes: (1024 * 1024).try_into().unwrap(),
                },
                workshop: None,
                scratchpad: false,
            },
            compaction: CompactionSettings {
                allow_finish_run: false,
                summary_tokens: 2_048.try_into().unwrap(),
                ..Default::default()
            },
        };
        config
            .check_headroom("Direct a short Space Wars stage play with a duck and a crow.")
            .expect("documented 64K Space Wars settings must satisfy initial context headroom");
    }

    #[test]
    fn stage_cleanup_resolution_enforces_exit_status_and_receipts() {
        // B1.5: handshake timeout / post-spawn failure with exit 2 or 1 or signal -> Uncertain.
        assert_eq!(
            resolve_stage_cleanup_status(true, false, None, Some(2)),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(true, true, None, Some(1)),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(true, true, Some(true), Some(2)),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(true, true, Some(true), None),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(false, false, None, None),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(false, false, None, Some(2)),
            CleanupResolution::Uncertain
        );
        // Contradictory: post-accept exit 0 without confirmed receipt -> Uncertain.
        assert_eq!(
            resolve_stage_cleanup_status(true, true, None, Some(0)),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(true, true, Some(false), Some(0)),
            CleanupResolution::Uncertain
        );
        // Contradictory pre-spawn exit 3 after `ready` or `cleaned` receipt -> Uncertain.
        assert_eq!(
            resolve_stage_cleanup_status(true, true, None, Some(3)),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(true, false, Some(true), Some(3)),
            CleanupResolution::Uncertain
        );
        assert_eq!(
            resolve_stage_cleanup_status(true, false, Some(false), Some(3)),
            CleanupResolution::Uncertain
        );
        // Valid settled paths:
        // 1) Post-accept Confirmed receipt + exit 0
        assert_eq!(
            resolve_stage_cleanup_status(true, true, Some(true), Some(0)),
            CleanupResolution::Settled
        );
        // 2) Pre-accept disconnect where supervisor ran to ECHILD and exited 0
        assert_eq!(
            resolve_stage_cleanup_status(false, false, None, Some(0)),
            CleanupResolution::Settled
        );
        // 3) Proven pre-spawn exit 3 (zero child ever created, no ready/cleaned observed)
        assert_eq!(
            resolve_stage_cleanup_status(true, false, None, Some(3)),
            CleanupResolution::Settled
        );
        assert_eq!(
            resolve_stage_cleanup_status(false, false, None, Some(3)),
            CleanupResolution::Settled
        );
    }

    #[tokio::test]
    async fn stage_session_compaction_framing_and_correlation_enforce_budgets_and_request_ids() {
        // N4: large response with 64 long bookmarks, 192 history entries, and 24 leases
        // compacts within encoded tool-message budget AND passes the real Playtime
        // controller's `fit_result` inside a 3-call batch under output_bytes=8192!
        let history: Vec<Value> = (0..192)
            .map(|i| {
                json!({
                    "index": i,
                    "start_tick": i * 6,
                    "end_tick": (i + 1) * 6,
                    "type": "hold",
                    "summary": format!("hold beat number {i} with extra narrative padding")
                })
            })
            .collect();
        let bookmarks: Vec<Value> = (0..64)
            .map(|i| {
                json!({
                    "name": format!("bookmark-{i:02}-{}", "x".repeat(52)),
                    "sim_tick": i * 10,
                    "entry_count": i
                })
            })
            .collect();
        let completed_leases: Vec<Value> = (0..24)
            .map(|i| {
                json!({
                    "lease_id": i,
                    "actor": "clock.duck:1",
                    "directive": "goto",
                    "status": "arrived"
                })
            })
            .collect();
        let mut resp = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 1152,
            "sim_seconds": 19.2,
            "history_len": history.len(),
            "bookmarks": bookmarks,
            "film_result": {"ok": true, "output_path": "/tmp/show.mp4"},
            "snapshot_image": {"width": 320, "height": 180, "bytes": 4200, "sha256": "a".repeat(64)},
            "history": history,
            "scene": {
                "scenario": "clock",
                "tick": 1152,
                "clock": {
                    "time_label": "00:00",
                    "lifecycle": "idle",
                    "arena_bounds": [-68.181816, -32.215908, 68.181816, 32.215908],
                    "floor_y": -32.215908,
                    "digit_perches": [[-46.0, 17.6], [-18.0, 17.6], [22.0, 17.6], [50.0, 17.6]],
                    "active_visitors": ["duck", "crow"]
                },
                "actors": [
                    {
                        "id": "clock.duck",
                        "pos": [12.345, -30.852],
                        "vel": [0.0, 0.0],
                        "posture": "grounded",
                        "facing": "left",
                        "brain": "scripted",
                        "lease": {"lease_id": 4, "directive": "hold", "target": "self", "status": "active", "remaining_ms": 12000}
                    },
                    {
                        "id": "clock.crow:0",
                        "pos": [-18.01, 17.62],
                        "vel": [0.0, 0.0],
                        "posture": "perched",
                        "facing": "right",
                        "brain": "scripted"
                    }
                ],
                "completed_leases": completed_leases
            },
        });
        assert!(encoded_stage_tool_message_bytes(&resp) > 20_000);
        compact_stage_session_response(&mut resp);
        let compact_encoded = encoded_stage_tool_message_bytes(&resp);
        assert!(
            compact_encoded <= STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES,
            "compacted encoded tool message was {compact_encoded} B > {STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES} B"
        );
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["sim_tick"], 1152);
        assert_eq!(resp["film_result"]["ok"], true);
        assert!(resp["history_omitted"].as_u64().unwrap_or(0) > 0);
        // Oversized state compaction keeps director actor coordinates & bounds intact!
        assert_eq!(resp["scene"]["actors"][0]["id"], "clock.duck");
        assert_eq!(resp["scene"]["actors"][0]["pos"], json!([12.3, -30.9]));
        assert_eq!(resp["scene"]["actors"][0]["lease"]["directive"], "hold");
        assert_eq!(resp["scene"]["clock"]["floor_y"], json!(-32.2));

        // Huge bookmarks array still triggers bookmark trimming + bookmarks_total preservation.
        let mut huge_bm = resp.clone();
        huge_bm.as_object_mut().unwrap().remove("bookmarks_total");
        huge_bm.as_object_mut().unwrap().remove("bookmarks_omitted");
        huge_bm["bookmarks"] = json!(
            (0..96)
                .map(|i| json!({"name": format!("bookmark-{i:03}-{}", "b".repeat(80)), "sim_tick": i * 10, "entry_count": i}))
                .collect::<Vec<_>>()
        );
        assert!(
            encoded_stage_tool_message_bytes(&huge_bm) > STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES
        );
        compact_stage_session_response(&mut huge_bm);
        assert!(
            encoded_stage_tool_message_bytes(&huge_bm) <= STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES
        );
        assert!(huge_bm["bookmarks_omitted"].as_u64().unwrap_or(0) > 0);
        assert_eq!(huge_bm["bookmarks_total"], 96);

        // S1: Realistic >2400 B Clock `state` passes through completely uncompacted,
        // and exact 7200 B vs 7201 B boundary toggles compaction deterministically.
        let make_sized_state = |target_bytes: usize| {
            let mut st = json!({
                "schema_version": 1,
                "ok": true,
                "op": "state",
                "sim_tick": 180,
                "sim_seconds": 3.0,
                "history_len": 3,
                "scene": {
                    "scenario": "clock",
                    "tick": 180,
                    "clock": {
                        "time_label": "00:00",
                        "lifecycle": "idle",
                        "arena_bounds": [-68.181816, -32.215908, 68.181816, 32.215908],
                        "floor_y": -32.215908,
                        "digit_perches": [[-46.0, 17.6], [-18.0, 17.6], [22.0, 17.6], [50.0, 17.6]],
                        "active_visitors": ["duck", "crow"]
                    },
                    "actors": (0..5).map(|i| json!({
                        "id": format!("clock.actor:{i}"),
                        "pos": [i as f64 * 10.0, -30.0],
                        "vel": [0.0, 0.0],
                        "posture": "grounded",
                        "facing": "right",
                        "brain": "scripted",
                        "current_goal": {"kind": "navigate", "pos": [0.0, -30.0], "label": "normal"}
                    })).collect::<Vec<_>>(),
                    "extra_pad": ""
                }
            });
            let base = encoded_stage_tool_message_bytes(&st);
            assert!(target_bytes > base, "target {target_bytes} <= base {base}");
            st["scene"]["extra_pad"] = json!("p".repeat(target_bytes - base));
            assert_eq!(encoded_stage_tool_message_bytes(&st), target_bytes);
            st
        };

        let mut mid_state = make_sized_state(3200);
        compact_stage_session_response(&mut mid_state);
        assert!(mid_state["scene"].get("compacted").is_none());
        assert_eq!(mid_state["scene"]["actors"].as_array().unwrap().len(), 5);

        let mut exact_7200 = make_sized_state(STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES);
        compact_stage_session_response(&mut exact_7200);
        assert!(exact_7200["scene"].get("compacted").is_none());

        let mut over_7201 = make_sized_state(STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES + 1);
        compact_stage_session_response(&mut over_7201);
        assert!(
            encoded_stage_tool_message_bytes(&over_7201) <= STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES
        );
        assert_eq!(over_7201["scene"]["compacted"], true);
        assert_eq!(over_7201["scene"]["actors"].as_array().unwrap().len(), 5);

        // N2: Malformed scene values (1e308 overflow, wrong-len pos/bounds, object id, bad perch)
        // are sanitized cleanly during director compaction without shifting perch indices.
        let mut malformed_scene = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 9,
            "scene": {
                "scenario": "clock",
                "tick": 9,
                "clock": {
                    "floor_y": 1e308,
                    "arena_bounds": [-1.0, -2.0, 3.0],
                    "digit_perches": [[-46.0, 17.6], [1e308, 0.0], [22.0, 17.6]]
                },
                "actors": [
                    {"id": {"nested": true}, "pos": [1e308, 0.0], "posture": 99, "lease": {"lease_id": "bad", "directive": "hold"}},
                    {"id": "clock.duck", "pos": [1.0], "posture": "grounded"}
                ],
                "pad": "z".repeat(8000)
            }
        });
        compact_stage_session_response(&mut malformed_scene);
        assert!(malformed_scene["scene"]["clock"].is_null());
        assert!(malformed_scene["scene"]["actors"][0].get("id").is_none());
        assert!(malformed_scene["scene"]["actors"][0].get("pos").is_none());
        assert!(
            malformed_scene["scene"]["actors"][0]["lease"]
                .get("lease_id")
                .is_none()
        );
        assert_eq!(
            malformed_scene["scene"]["actors"][0]["lease"]["directive"],
            "hold"
        );
        assert!(malformed_scene["scene"]["actors"][1].get("pos").is_none());

        // N1/N4: Failed `finish` with 16 KiB noisy stderr compacts well under an
        // 8-call controller quota (1024 B) while preserving export_outcome="uncertain".
        let mut noisy_err = StageExchangeError::transport(
            true,
            "stage-session crashed after finish",
        )
        .into_json("finish", "E".repeat(16 * 1024), false);
        assert!(encoded_stage_tool_message_bytes(&noisy_err) > 16_000);
        compact_stage_session_response(&mut noisy_err);
        assert!(encoded_stage_tool_message_bytes(&noisy_err) <= 960);
        assert_eq!(noisy_err["ok"], false);
        assert_eq!(noisy_err["export_outcome"], "uncertain");
        assert_eq!(noisy_err["session_closed"], true);

        // Verify BOTH scenarios by inspecting the ACTUAL post-fit `EffectKind::Model`
        // messages delivered to the model on step 2 (not pre-fit `Event::ToolResult`).
        struct BatchInspectEffects {
            call_count: usize,
            resp: Value,
            images: Vec<playtime_engine::ImageAttachment>,
            step: usize,
            observed_tool_messages: Arc<std::sync::Mutex<Vec<Value>>>,
        }
        #[async_trait::async_trait]
        impl Effects for BatchInspectEffects {
            async fn execute(
                &mut self,
                effect: &Effect,
                _deadline: Instant,
                _cancel: CancellationToken,
                _chunks: mpsc::Sender<Value>,
            ) -> Outcome {
                match &effect.kind {
                    EffectKind::StartWorkspace => Outcome::WorkspaceStarted,
                    EffectKind::Model(req) => {
                        self.step += 1;
                        if self.step == 1 {
                            let calls: Vec<Value> = (0..self.call_count)
                                .map(|_| {
                                    json!({
                                        "function": {
                                            "name": "spacewars_stage_session",
                                            "arguments": {"request": {"op": "state"}}
                                        }
                                    })
                                })
                                .collect();
                            Outcome::ModelCompleted {
                                response: ModelResponse {
                                    message: json!({
                                        "role": "assistant",
                                        "content": "",
                                        "tool_calls": calls,
                                    }),
                                    done: true,
                                    prompt_tokens: Some(400),
                                    generated_tokens: Some(64),
                                },
                                finish_reason: "tool_calls".into(),
                            }
                        } else {
                            let tool_msgs: Vec<Value> = req
                                .messages
                                .iter()
                                .filter(|m| m["role"] == "tool")
                                .cloned()
                                .collect();
                            *self.observed_tool_messages.lock().unwrap() = tool_msgs;
                            Outcome::ModelCompleted {
                                response: ModelResponse {
                                    message: json!({"role": "assistant", "content": "Done."}),
                                    done: true,
                                    prompt_tokens: Some(1200),
                                    generated_tokens: Some(10),
                                },
                                finish_reason: "stop".into(),
                            }
                        }
                    }
                    EffectKind::Tool(_) => {
                        if self.images.is_empty() {
                            Outcome::Tool(self.resp.clone())
                        } else {
                            Outcome::ToolWithImages {
                                result: self.resp.clone(),
                                images: self.images.clone(),
                            }
                        }
                    }
                    EffectKind::Cleanup => Outcome::Cleaned(vec![]),
                    _ => Outcome::Failed("unexpected effect".into()),
                }
            }
            async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
                vec![]
            }
        }

        let run_batch_check_with_images =
            |tag: &str,
             call_count: usize,
             payload: Value,
             images: Vec<playtime_engine::ImageAttachment>| {
                let tag = tag.to_owned();
                async move {
                    let dir = std::env::temp_dir().join(format!(
                        "playtime-n4-fit-{tag}-{}",
                        playtime_local::Token::generate().unwrap().expose()
                    ));
                    playtime_local::PrivateDirectory::open(&dir, true).unwrap();
                    let session_dir = dir.join("session");
                    playtime_local::PrivateDirectory::open(&session_dir, true).unwrap();
                    let ws = SpacewarsWorkspace::open(
                        SpacewarsTarget::Simulated,
                        false,
                        false,
                        dir.join("notes.md"),
                    )
                    .unwrap();
                    let cfg = ConversationConfig {
                        schema_version: 2,
                        model: Sha256Digest::new("0".repeat(64)).unwrap(),
                        workspace: Sha256Digest::new("1".repeat(64)).unwrap(),
                        instructions: crate::prompt::AgentPrompt::Playtime.spacewars_instructions(),
                        inventory: ws.inventory(),
                        mode: RunMode::Simulation,
                        execution: ExecutionConfig {
                            tool_profile: ToolProfile::SpacewarsV1,
                            tool_policy: ToolPolicy::Simulation,
                            sampling_seed: 7,
                            limits: CommonLimits {
                                wall_seconds: 60.try_into().unwrap(),
                                generated_tokens: 4_096.try_into().unwrap(),
                                tokens_per_call: 2_048.try_into().unwrap(),
                                context_tokens: 65_536.try_into().unwrap(),
                                model_seconds: 30.try_into().unwrap(),
                                command_seconds: 30.try_into().unwrap(),
                                output_bytes: 8_192.try_into().unwrap(),
                                log_bytes: (1024 * 1024).try_into().unwrap(),
                            },
                            workshop: None,
                            scratchpad: false,
                        },
                        compaction: CompactionSettings {
                            allow_finish_run: false,
                            summary_tokens: 2_048.try_into().unwrap(),
                            ..Default::default()
                        },
                    };
                    let session = Session::create(&session_dir, cfg).unwrap();
                    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
                    let effects = Arc::new(Mutex::new(BatchInspectEffects {
                        call_count,
                        resp: payload,
                        images,
                        step: 0,
                        observed_tool_messages: Arc::clone(&observed),
                    }));
                    let (tx, mut rx) = runtime::events();
                    let done = runtime::run_turn(
                        session,
                        "Inspect stage".into(),
                        effects,
                        tx,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                    while rx.try_recv().is_ok() {}
                    assert_eq!(done.result.reason, StopReason::AgentFinished);
                    let msgs = observed.lock().unwrap().clone();
                    let _ = fs::remove_dir_all(&dir);
                    msgs
                }
            };
        let run_batch_check = |tag: &str, call_count: usize, payload: Value| {
            run_batch_check_with_images(tag, call_count, payload, Vec::new())
        };

        // B1: Two ~4 KiB snapshot responses with valid 320x180 PNG attachments in one
        // exchange stay strictly within output_bytes=8192 after multimodal wrapping.
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(320, 180, image::Rgba([20, 40, 80, 255]));
        img.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
        let snap_attachment = playtime_engine::ImageAttachment::from_bytes(
            "image/png",
            &png_bytes,
            Some(320),
            Some(180),
            Some("stage.png".into()),
        )
        .unwrap();
        let mut snap_state = make_sized_state(3930);
        compact_stage_session_response(&mut snap_state);
        let two_snap_msgs =
            run_batch_check_with_images("2call-snap-b1", 2, snap_state, vec![snap_attachment])
                .await;
        assert_eq!(two_snap_msgs.len(), 2);
        let aggregate_snap_bytes: u64 = two_snap_msgs
            .iter()
            .map(playtime_engine::message_context_text_bytes)
            .sum();
        assert!(
            aggregate_snap_bytes <= 8_192,
            "B1 regression: 2-snapshot batch aggregate retained text bytes {aggregate_snap_bytes} > 8192"
        );

        // B2: 20-actor response compacted by adapter (16 + 4 omitted) then re-compacted
        // through the real controller in 4-call (12 + 8 omitted) and 8-call (actor_count=20) batches.
        let mut twenty_actors = json!({
            "schema_version": 1,
            "ok": true,
            "op": "state",
            "sim_tick": 777,
            "scene": {
                "scenario": "clock",
                "tick": 777,
                "actors": (0..20).map(|i| json!({
                    "id": format!("clock.actor.stage_performer_entry_00{i:02}"),
                    "pos": [i as f64, -10.0],
                    "posture": "grounded",
                    "facing": "right",
                    "brain": "scripted-performer-brain",
                    "verbose_pad": "x".repeat(360)
                })).collect::<Vec<_>>()
            }
        });
        assert!(
            encoded_stage_tool_message_bytes(&twenty_actors)
                > STAGE_RESPONSE_COMPACT_THRESHOLD_BYTES
        );
        compact_stage_session_response(&mut twenty_actors);
        assert_eq!(
            twenty_actors["scene"]["actors"].as_array().unwrap().len(),
            16
        );
        assert_eq!(twenty_actors["scene"]["actors_omitted"], 4);
        assert!(
            encoded_stage_tool_message_bytes(&twenty_actors) > 2_048,
            "adapter output must exceed 4-call quota (2048 B) to exercise controller re-compaction"
        );
        let four_actor_msgs = run_batch_check("4call-actors-b2", 4, twenty_actors.clone()).await;
        assert_eq!(four_actor_msgs.len(), 4);
        let first_four: Value =
            serde_json::from_str(four_actor_msgs[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(first_four["scene"]["actors"].as_array().unwrap().len(), 12);
        assert_eq!(first_four["scene"]["actors_omitted"], 8);
        for msg in &four_actor_msgs {
            let parsed: Value = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
            let retained = parsed["scene"]["actors"].as_array().unwrap().len() as u64;
            let omitted = parsed["scene"]["actors_omitted"].as_u64().unwrap();
            assert_eq!(retained + omitted, 20);
        }
        let eight_actor_msgs = run_batch_check("8call-actors-b2", 8, twenty_actors).await;
        assert_eq!(eight_actor_msgs.len(), 8);
        let first_eight: Value =
            serde_json::from_str(eight_actor_msgs[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(first_eight["scene"]["actor_count"], 20);
        for msg in &eight_actor_msgs {
            let parsed: Value = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
            if let Some(count) = parsed["scene"]["actor_count"].as_u64() {
                assert_eq!(count, 20);
            } else {
                let retained = parsed["scene"]["actors"].as_array().unwrap().len() as u64;
                let omitted = parsed["scene"]["actors_omitted"].as_u64().unwrap();
                assert_eq!(retained + omitted, 20);
            }
        }

        // 1) 3-call batch of bulky 64-bookmark + 192-history `state` under output_bytes=8192
        let three_msgs = run_batch_check("3call", 3, resp.clone()).await;
        assert_eq!(three_msgs.len(), 3);
        for msg in &three_msgs {
            let content = msg["content"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(content).unwrap();
            assert!(
                parsed.get("context_truncated").is_none(),
                "N4 regression: 3-call stage response hit generic controller truncation: {parsed}"
            );
            assert_eq!(parsed["ok"], true);
            assert_eq!(parsed["sim_tick"], 1152);
            assert_eq!(parsed["film_result"]["ok"], true);
        }

        // 2) 8-call batch of 16 KiB-stderr `finish` error (`export_outcome="uncertain"`) under output_bytes=8192
        let eight_msgs = run_batch_check("8call-err", 8, noisy_err.clone()).await;
        assert_eq!(eight_msgs.len(), 8);
        for msg in &eight_msgs {
            let content = msg["content"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(content).unwrap();
            assert!(
                parsed.get("context_truncated").is_none(),
                "N1/N4 regression: 8-call finish error hit generic truncation: {parsed}"
            );
            assert_eq!(parsed["ok"], false);
            assert_eq!(parsed["export_outcome"], "uncertain");
            assert_eq!(parsed["session_closed"], true);
        }

        // 3) 8-call batch with Unicode stderr (`é` x 200 -> UTF-16 JSON-escaped expansion in controller!)
        let mut unicode_err = StageExchangeError {
            dispatched: true,
            kind: StageExchangeErrorKind::TimedOut,
        }
        .into_json("finish", "é".repeat(200), false);
        compact_stage_session_response(&mut unicode_err);
        assert!(encoded_stage_tool_message_bytes(&unicode_err) <= 960);
        let unicode_msgs = run_batch_check("8call-unicode", 8, unicode_err).await;
        assert_eq!(unicode_msgs.len(), 8);
        for msg in &unicode_msgs {
            let content = msg["content"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(content).unwrap();
            assert!(
                parsed.get("context_truncated").is_none(),
                "N1/N4 regression: Unicode 8-call finish error hit generic truncation: {parsed}"
            );
            assert_eq!(parsed["ok"], false);
            assert_eq!(parsed["export_outcome"], "uncertain");
            assert_eq!(parsed["session_closed"], true);
        }

        // 4) N4 + B5: 8-call batch of successful bulky `step` responses (already
        //    pre-compacted with `bookmarks_total: 64` + 8 bookmarks, `condition_matched: false`,
        //    and `steps_taken: 900`) under output_bytes=8192 preserves ALL authoritative
        //    fields without overwriting `bookmarks_total` with the shortened array length!
        let mut step_resp = resp.clone();
        step_resp["op"] = json!("step");
        step_resp["condition_matched"] = json!(false);
        step_resp["steps_taken"] = json!(900);
        compact_stage_session_response(&mut step_resp);
        assert_eq!(step_resp["bookmarks_total"], 64);
        let eight_state_msgs = run_batch_check("8call-state", 8, step_resp).await;
        assert_eq!(eight_state_msgs.len(), 8);
        for msg in &eight_state_msgs {
            let content = msg["content"].as_str().unwrap();
            let parsed: Value = serde_json::from_str(content).unwrap();
            assert_eq!(
                parsed["ok"], true,
                "missing ok in 8-call state batch: {parsed}"
            );
            assert_eq!(parsed["op"], "step");
            assert_eq!(parsed["sim_tick"], 1152);
            assert_eq!(
                parsed["bookmarks_total"], 64,
                "B5 regression: controller compaction overwrote bookmarks_total: {parsed}"
            );
            assert_eq!(
                parsed["condition_matched"], false,
                "B5 regression: controller compaction dropped condition_matched: {parsed}"
            );
            assert_eq!(
                parsed["steps_taken"], 900,
                "B5 regression: controller compaction dropped steps_taken: {parsed}"
            );
        }

        // 5) N4: 2-call representative schema batch AND 1-call oversized schema (>8 KiB)
        // both preserve `ok`, `data.schema_version`, and `data.playtime_constraints`.
        let representative_schema = json!({
            "ok": true,
            "exit_code": 0,
            "data": {
                "schema_version": 1,
                "operations": {
                    "start": {"description": "S".repeat(1600)},
                    "step": {"description": "T".repeat(1600)},
                    "rewind": {"description": "R".repeat(1000)},
                },
                "playtime_constraints": stage_session_playtime_constraints(),
            }
        });
        assert!(encoded_stage_tool_message_bytes(&representative_schema) > 4200);
        let two_schema_msgs = run_batch_check("2call-schema", 2, representative_schema).await;
        assert_eq!(two_schema_msgs.len(), 2);
        for msg in &two_schema_msgs {
            let parsed: Value = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
            assert_eq!(parsed["ok"], true);
            assert_eq!(parsed["data"]["schema_version"], 1);
            assert!(parsed["data"]["playtime_constraints"].is_object());
        }

        let oversized_schema = json!({
            "ok": true,
            "exit_code": 0,
            "data": {
                "schema_version": 1,
                "operations": {
                    "start": {"description": "S".repeat(4500)},
                    "step": {"description": "T".repeat(4500)},
                },
                "playtime_constraints": stage_session_playtime_constraints(),
            }
        });
        assert!(encoded_stage_tool_message_bytes(&oversized_schema) > 8500);
        let one_schema_msgs = run_batch_check("1call-big-schema", 1, oversized_schema).await;
        assert_eq!(one_schema_msgs.len(), 1);
        let parsed_big: Value =
            serde_json::from_str(one_schema_msgs[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(parsed_big["ok"], true);
        assert_eq!(parsed_big["data"]["schema_version"], 1);
        assert!(parsed_big["data"]["playtime_constraints"].is_object());

        // 6) N4: Malformed error response with a 3,000-character string `sim_tick`
        // still compacts strictly within 960 encoded bytes!
        let mut malformed_sim_tick = json!({
            "ok": false,
            "op": "finish",
            "sim_tick": "X".repeat(3000),
            "export_outcome": "uncertain",
            "cleanup_uncertain": true,
            "session_closed": true,
            "error": "boom",
        });
        compact_stage_session_response(&mut malformed_sim_tick);
        assert!(
            encoded_stage_tool_message_bytes(&malformed_sim_tick) <= 960,
            "malformed sim_tick evaded compaction: {} B",
            encoded_stage_tool_message_bytes(&malformed_sim_tick)
        );
        assert_eq!(malformed_sim_tick["ok"], false);
        assert_eq!(malformed_sim_tick["op"], "finish");
        assert_eq!(malformed_sim_tick["export_outcome"], "uncertain");
        assert!(malformed_sim_tick.get("sim_tick").is_none());

        // B2: response envelope & strict request_id correlation checks (NO missing-id loophole).
        let good = json!({"schema_version": 1, "ok": true, "op": "step", "request_id": 7});
        assert!(validate_stage_response_envelope(&good, "step", Some(7)).is_ok());
        assert!(validate_stage_response_envelope(&good, "finish", Some(7)).is_err());
        assert!(validate_stage_response_envelope(&good, "step", Some(8)).is_err());

        let missing_id = json!({"schema_version": 1, "ok": true, "op": "step"});
        assert!(validate_stage_response_envelope(&missing_id, "step", Some(7)).is_err());

        let parse_err_no_id =
            json!({"schema_version": 1, "ok": false, "op": "request", "error": "bad json"});
        assert!(
            validate_stage_response_envelope(&parse_err_no_id, "step", Some(7)).is_err(),
            "B2: missing request_id must be rejected even on op='request' errors"
        );
        let parse_err_with_id = json!({"schema_version": 1, "ok": false, "op": "request", "request_id": 7, "error": "bad field"});
        assert!(validate_stage_response_envelope(&parse_err_with_id, "step", Some(7)).is_ok());

        let parse_err_wrong_id = json!({"schema_version": 1, "ok": false, "op": "request", "request_id": 3, "error": "stale"});
        assert!(validate_stage_response_envelope(&parse_err_wrong_id, "step", Some(7)).is_err());

        let bad_ver = json!({"schema_version": 2, "ok": true, "op": "step", "request_id": 7});
        assert!(validate_stage_response_envelope(&bad_ver, "step", Some(7)).is_err());

        // B4: BoundedLineReader preserves partial frame bytes across cancellation!
        let (mut writer, reader) = tokio::io::duplex(256);
        let mut framed = BoundedLineReader::new(reader, 1024);
        writer
            .write_all(b"{\"event\":\"cleaned\",\"confirmed\":true}")
            .await
            .unwrap();
        let cancel_mid = CancellationToken::new();
        let cancel_trigger = cancel_mid.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_trigger.cancel();
        });
        let interrupted = tokio::select! {
            _ = cancel_mid.cancelled() => true,
            _ = framed.next_line() => false,
        };
        assert!(interrupted, "read should cancel mid-frame before newline");
        assert!(
            framed.has_buffered(),
            "partial bytes must remain buffered across cancellation"
        );
        writer.write_all(b"\n").await.unwrap();
        let ev = read_supervisor_event(&mut framed).await;
        assert_eq!(
            ev,
            SupervisorEvent::Cleaned {
                confirmed: true,
                leader_exited_early: false,
                exit_code: None,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_refuses_preexisting_symlink_and_writes_regular_file() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-write-atomic-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"untouched").unwrap();
        let link = dir.join("dest.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let err = write_atomic(&link, b"overwrite").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");

        let regular = dir.join("regular.txt");
        write_atomic(&regular, b"first").unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"first");
        write_atomic(&regular, b"second").unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"second");

        // No stray `.tmp` files remain in `dir`.
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover tmp files: {leftover:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_stage_cleanup_resumes_interrupted_control_write() {
        use std::future::Future;
        use std::task::{Context, Waker};

        // B1.5 regression (zero child processes): dropping `await_cleaned()` while
        // the first `terminate\n` write is pending due to Tokio coop exhaustion
        // must preserve exact `command_written` so the retry delivers all 10 bytes.
        for interrupt_first_poll in [true, false] {
            let (client, mut peer) = tokio::net::UnixStream::pair().unwrap();
            let (r, w) = client.into_split();
            let mut pending = PendingStageCleanup {
                control_writer: Some(w),
                control_reader: Some(BoundedLineReader::new(r, 1024)),
                supervisor: None,
                stderr_task: None,
                session_root: PathBuf::new(),
                command_bytes: b"terminate\n",
                command_written: 0,
                write_deadline: None,
                had_control_channel: true,
                saw_ready: true,
                confirmed_event: None,
                leader_exit_code: None,
                supervisor_reaped: false,
                supervisor_exit_code: None,
                settled: false,
                permanently_uncertain: false,
            };
            pending
                .control_writer
                .as_ref()
                .unwrap()
                .writable()
                .await
                .unwrap();

            if interrupt_first_poll {
                for _ in 0..256 {
                    if !tokio::task::coop::has_budget_remaining() {
                        break;
                    }
                    tokio::task::consume_budget().await;
                }
                assert!(!tokio::task::coop::has_budget_remaining());
                {
                    let mut fut =
                        Box::pin(pending.await_cleaned(Instant::now() + Duration::from_secs(1)));
                    let waker = Waker::noop();
                    let mut cx = Context::from_waker(waker);
                    assert!(
                        fut.as_mut().poll(&mut cx).is_pending(),
                        "first poll with exhausted coop budget must yield Pending"
                    );
                }
                assert_eq!(
                    pending.command_written, 0,
                    "cancelled pending write must NOT advance command_written"
                );
                assert!(pending.control_writer.is_some());
                tokio::task::yield_now().await;
            }

            let mut buf = [0u8; 32];
            let (_res, read_res) = tokio::join!(
                pending.await_cleaned(Instant::now() + Duration::from_millis(80)),
                tokio::time::timeout(Duration::from_millis(60), peer.read(&mut buf))
            );
            let n = read_res
                .expect("peer must receive teardown command even after interrupted poll")
                .expect("peer read ok");
            assert_eq!(
                &buf[..n],
                b"terminate\n",
                "interrupted_first_poll={interrupt_first_poll}"
            );
        }
    }

    #[tokio::test]
    async fn live_scene_cue_wait_any_voiced_say_and_compaction_detail_preservation() {
        // 1. CLI forwarding for spacewars_scene_cue and voiced spacewars_scene_say.
        let (cue_cli, summary) = build_app_mutation_cli(
            "spacewars_scene_cue",
            &json!({
                "cue": {
                    "beats": [
                        {"type": "sfx", "sound": "rimshot"},
                        {"type": "camera", "mode": "focus", "zoom": 2.0}
                    ],
                    "interrupt_speech": true
                },
                "expect_scenario_revision": 3,
                "timeout_secs": 5
            }),
        )
        .unwrap();
        assert!(summary.contains("2 beat(s)"));
        assert_eq!(&cue_cli[0..4], &["scene", "cue", "--json", "--json-input"]);
        assert!(cue_cli[4].contains("\"interrupt_speech\":true"));
        assert!(cue_cli.contains(&"--expect-scenario-revision".to_owned()));
        assert!(cue_cli.contains(&"--timeout".to_owned()));

        let (say_cli, _) = build_app_mutation_cli(
            "spacewars_scene_say",
            &json!({
                "actor": "clock.duck",
                "text": "Live voice!",
                "voice": "espeak:en-us",
                "rate_wpm": 185,
                "interrupt": true
            }),
        )
        .unwrap();
        assert!(say_cli.contains(&"--voice=espeak:en-us".to_owned()));
        assert!(say_cli.contains(&"--rate-wpm".to_owned()));
        assert!(say_cli.contains(&"185".to_owned()));
        assert!(say_cli.contains(&"--interrupt".to_owned()));

        // 2. App-control gating and simulated execution for spacewars_scene_cue + spacewars_scene_wait(any).
        let dir = std::env::temp_dir().join(format!(
            "playtime-spacewars-cue-test-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("notes.md");
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        let mut ro_ws =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, false, false, notes.clone())
                .unwrap();
        let Outcome::Tool(gated) = ro_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_cue".into(),
                    arguments: json!({"cue": {"beat": {"type": "sfx", "sound": "rimshot"}}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool outcome");
        };
        assert_eq!(gated["pending_confirmation"], true);
        assert_eq!(gated["tool"], "spacewars_scene_cue");

        let mut sim_ws =
            SpacewarsWorkspace::open(SpacewarsTarget::Simulated, true, false, notes.clone())
                .unwrap();
        let Outcome::Tool(cue_res) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_cue".into(),
                    arguments: json!({"cue": {"beats": [
                        {"type": "trigger", "event": "duck"},
                        {"type": "sfx", "sound": "rimshot"}
                    ]}}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool outcome");
        };
        assert_eq!(cue_res["ok"], true);
        assert_eq!(cue_res["data"]["applied_beats"], 2);
        // N1: trigger duck beat actually spawns clock.duck in simulated state!
        assert!(
            cue_res["data"]["state"]["actors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["id"] == "clock.duck")
        );
        assert_eq!(cue_res["data"]["unsimulated_beats"], json!(["sfx"]));

        // N1: `any` evaluates predicates honestly (`speech_idle` wins over false `human_takeover`).
        let Outcome::Tool(wait_res) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_wait".into(),
                    arguments: json!({
                        "any": [
                            {"name": "human_takeover", "human_takeover": true},
                            {"name": "done", "speech_idle": true}
                        ]
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool outcome");
        };
        assert_eq!(wait_res["ok"], true);
        assert_eq!(wait_res["data"]["matched_index"], 1);
        assert_eq!(wait_res["data"]["matched_name"], "done");

        // N1: `actor_absent` fails honestly while clock.duck is present, and paused / over-budget tick waits fail.
        let Outcome::Tool(absent_fail) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_wait".into(),
                    arguments: json!({"actor_absent": "clock.duck", "timeout_secs": 1}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool outcome");
        };
        assert_eq!(absent_fail["ok"], false);
        assert_eq!(absent_fail["timed_out"], true);

        let Outcome::Tool(over_budget) = sim_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_scene_wait".into(),
                    arguments: json!({"ticks": 36000, "timeout_secs": 1}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool outcome");
        };
        assert_eq!(over_budget["ok"], false);
        assert_eq!(over_budget["timed_out"], true);

        // CLI argument hardening: flag-like voice values use `--voice=<val>`.
        let (say_cli, _) = build_app_mutation_cli(
            "spacewars_scene_say",
            &json!({"actor": "clock.duck", "text": "Quack", "voice": "--interrupt"}),
        )
        .unwrap();
        assert!(say_cli.iter().any(|a| a == "--voice=--interrupt"));

        // 3. compact_stage_scene_director_summary retains actor `detail`.
        let scene_val = json!({
            "scenario": "clock",
            "tick": 120,
            "actors": [
                {
                    "id": "clock.tank:0",
                    "posture": "aiming",
                    "facing": "right",
                    "brain": "scripted",
                    "detail": "reload=0.4s turret=+25deg",
                    "pos": [-20.0, -32.0]
                }
            ]
        });
        let compacted = compact_stage_scene_director_summary(scene_val.as_object().unwrap());
        assert_eq!(
            compacted["actors"][0]["detail"],
            "reload=0.4s turret=+25deg"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn controller_batch_preserves_live_scene_wait_and_gated_cue_under_8k_budget() {
        use playtime_engine::{Effect, EffectKind, ModelResponse, Outcome};
        use tokio::sync::Mutex;

        struct LiveBatchEffects {
            tool_name: String,
            tool_args: Value,
            call_count: usize,
            resp: Value,
            step: usize,
            observed_tool_messages: Arc<std::sync::Mutex<Vec<Value>>>,
        }

        #[async_trait::async_trait]
        impl Effects for LiveBatchEffects {
            async fn execute(
                &mut self,
                effect: &Effect,
                _deadline: Instant,
                _cancel: CancellationToken,
                _chunks: mpsc::Sender<Value>,
            ) -> Outcome {
                match &effect.kind {
                    EffectKind::StartWorkspace => Outcome::WorkspaceStarted,
                    EffectKind::Model(req) => {
                        self.step += 1;
                        if self.step == 1 {
                            let calls: Vec<Value> = (0..self.call_count)
                                .map(|_| {
                                    json!({
                                        "function": {
                                            "name": self.tool_name,
                                            "arguments": self.tool_args,
                                        }
                                    })
                                })
                                .collect();
                            Outcome::ModelCompleted {
                                response: ModelResponse {
                                    message: json!({
                                        "role": "assistant",
                                        "content": "",
                                        "tool_calls": calls,
                                    }),
                                    done: true,
                                    prompt_tokens: Some(400),
                                    generated_tokens: Some(64),
                                },
                                finish_reason: "tool_calls".into(),
                            }
                        } else {
                            let tool_msgs: Vec<Value> = req
                                .messages
                                .iter()
                                .filter(|m| m["role"] == "tool")
                                .cloned()
                                .collect();
                            *self.observed_tool_messages.lock().unwrap() = tool_msgs;
                            Outcome::ModelCompleted {
                                response: ModelResponse {
                                    message: json!({"role": "assistant", "content": "Done."}),
                                    done: true,
                                    prompt_tokens: Some(1200),
                                    generated_tokens: Some(10),
                                },
                                finish_reason: "stop".into(),
                            }
                        }
                    }
                    EffectKind::Tool(_) => Outcome::Tool(self.resp.clone()),
                    EffectKind::Cleanup => Outcome::Cleaned(vec![]),
                    _ => Outcome::Failed("unexpected effect".into()),
                }
            }
            async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
                vec![]
            }
        }

        let run_live_batch =
            |tag: &str, tool_name: &str, tool_args: Value, call_count: usize, payload: Value| {
                let tag = tag.to_owned();
                let tool_name = tool_name.to_owned();
                async move {
                    let dir = std::env::temp_dir().join(format!(
                        "playtime-b2-live-{tag}-{}",
                        playtime_local::Token::generate().unwrap().expose()
                    ));
                    playtime_local::PrivateDirectory::open(&dir, true).unwrap();
                    let session_dir = dir.join("session");
                    playtime_local::PrivateDirectory::open(&session_dir, true).unwrap();
                    let ws = SpacewarsWorkspace::open(
                        SpacewarsTarget::Simulated,
                        false,
                        false,
                        dir.join("notes.md"),
                    )
                    .unwrap();
                    let cfg = ConversationConfig {
                        schema_version: 2,
                        model: Sha256Digest::new("0".repeat(64)).unwrap(),
                        workspace: Sha256Digest::new("1".repeat(64)).unwrap(),
                        instructions: crate::prompt::AgentPrompt::Playtime.spacewars_instructions(),
                        inventory: ws.inventory(),
                        mode: RunMode::Simulation,
                        execution: ExecutionConfig {
                            tool_profile: ToolProfile::SpacewarsV1,
                            tool_policy: ToolPolicy::Simulation,
                            sampling_seed: 7,
                            limits: CommonLimits {
                                wall_seconds: 60.try_into().unwrap(),
                                generated_tokens: 4_096.try_into().unwrap(),
                                tokens_per_call: 2_048.try_into().unwrap(),
                                context_tokens: 65_536.try_into().unwrap(),
                                model_seconds: 30.try_into().unwrap(),
                                command_seconds: 30.try_into().unwrap(),
                                output_bytes: 8_192.try_into().unwrap(),
                                log_bytes: (1024 * 1024).try_into().unwrap(),
                            },
                            workshop: None,
                            scratchpad: false,
                        },
                        compaction: CompactionSettings {
                            allow_finish_run: false,
                            summary_tokens: 2_048.try_into().unwrap(),
                            ..Default::default()
                        },
                    };
                    let session = Session::create(&session_dir, cfg).unwrap();
                    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
                    let effects = Arc::new(Mutex::new(LiveBatchEffects {
                        tool_name,
                        tool_args,
                        call_count,
                        resp: payload,
                        step: 0,
                        observed_tool_messages: Arc::clone(&observed),
                    }));
                    let (tx, mut rx) = runtime::events();
                    let done = runtime::run_turn(
                        session,
                        "Direct the live stage.".into(),
                        effects,
                        tx,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                    while rx.try_recv().is_ok() {}
                    assert_eq!(done.result.reason, StopReason::AgentFinished);
                    let msgs = observed.lock().unwrap().clone();
                    let _ = fs::remove_dir_all(&dir);
                    msgs
                }
            };

        // B2a: 4-call batch of >2,048 B `spacewars_scene_wait(any)` retains winning event & actor detail.
        let wait_payload = json!({
            "ok": true,
            "data": {
                "schema_version": 1,
                "matched_index": 1,
                "matched_name": "crow_takeover",
                "matched_description": "actor=clock.crow, human-takeover",
                "elapsed_ms": 210,
                "state": {
                    "scenario": "clock",
                    "scenario_revision": 2,
                    "tick": 500,
                    "actors": (0..8).map(|i| json!({
                        "id": format!("clock.crow:{i}"),
                        "posture": "perched",
                        "facing": "right",
                        "brain": "scripted",
                        "detail": "digit=1 pecks=3",
                        "pos": [-10.0 + i as f64, 14.0],
                        "vel": [0.0, 0.0],
                        "lease": {"lease_id": 7, "directive": "perch", "target": "digit(1)", "status": "arrived", "remaining_ms": 3000}
                    })).collect::<Vec<_>>()
                }
            }
        });
        let wait_msgs = run_live_batch(
            "wait4",
            "spacewars_scene_wait",
            json!({"any": [{"name": "crow_takeover", "human_takeover": true}]}),
            4,
            wait_payload,
        )
        .await;
        assert_eq!(wait_msgs.len(), 4);
        let parsed_wait: Value =
            serde_json::from_str(wait_msgs[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(parsed_wait["ok"], true);
        assert_eq!(parsed_wait["data"]["matched_index"], 1);
        assert_eq!(parsed_wait["data"]["matched_name"], "crow_takeover");
        assert_eq!(
            parsed_wait["data"]["state"]["actors"][0]["detail"],
            "digit=1 pecks=3"
        );

        // B2b: 2-call batch of >4,096 B gated `spacewars_scene_cue` preserves `pending_confirmation` & `summary`.
        let big_cue = json!({
            "beats": (0..7).map(|i| json!({
                "type": "say",
                "actor": "clock.duck",
                "text": format!("Line {i}: {}", "A".repeat(110))
            })).collect::<Vec<_>>(),
            "interrupt_speech": true
        });
        let cue_payload = json!({
            "ok": false,
            "pending_confirmation": true,
            "vetoed": true,
            "category": "app_control",
            "reason": "app_control_disabled",
            "tool": "spacewars_scene_cue",
            "summary": "Apply live scene cue (7 beat(s): say, say, say, say, …) [INTERRUPT SPEECH]",
            "cli_program": "spacewars-cli",
            "cli_args": ["scene", "cue", "--json", "--json-input", serde_json::to_string(&big_cue).unwrap()],
            "display_command": format!("spacewars-cli scene cue --json-input {}", serde_json::to_string(&big_cue).unwrap()),
            "args": {"cue": big_cue}
        });
        let cue_msgs = run_live_batch(
            "cue2",
            "spacewars_scene_cue",
            json!({"cue": {"beat": {"type": "sfx", "sound": "rimshot"}}}),
            2,
            cue_payload,
        )
        .await;
        assert_eq!(cue_msgs.len(), 2);
        let parsed_cue: Value =
            serde_json::from_str(cue_msgs[0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(parsed_cue["ok"], false);
        assert_eq!(parsed_cue["pending_confirmation"], true);
        assert_eq!(parsed_cue["tool"], "spacewars_scene_cue");
        assert!(
            parsed_cue["summary"]
                .as_str()
                .is_some_and(|s| s.contains("INTERRUPT SPEECH"))
        );
    }
}
