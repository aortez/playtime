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
    io::{Cursor, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const PROFILE: &str = "spacewars-v1";
const MAX_NOTES_BYTES: usize = 16 * 1024;
const MAX_STDOUT_BYTES: usize = 128 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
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
    sim: Option<SimSpacewars>,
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
            sim,
        })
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
        if fs::create_dir_all(&dir).is_ok() {
            let _ = write_atomic(&dir.join(format!("{sha256}.{ext}")), bytes);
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

    async fn tool_status(&self, deadline: Instant, cancel: CancellationToken) -> Result<Value> {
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
        let args = vec![
            "--socket".to_owned(),
            socket.display().to_string(),
            "status".to_owned(),
        ];
        let mut out = run_cli_command(spacewars_cli, &args, deadline, cancel).await;
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "socket".into(),
                json!(socket.to_string_lossy().into_owned()),
            );
            obj.insert("training_remote".into(), json!(training_remote));
            obj.insert(
                "film_dir".into(),
                json!(film_dir.as_ref().map(|p| p.to_string_lossy().into_owned())),
            );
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
        &self,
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

        if get_schema {
            let cli_args = vec![OsString::from("--film-schema")];
            return Ok(run_cli_command_os(engine_client, &cli_args, deadline, cancel).await);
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

        let mut out = run_cli_command_os(engine_client, &cli_args, deadline, cancel).await;
        if let Err(cleanup_err) = guard.cleanup_now()
            && let Some(obj) = out.as_object_mut()
        {
            obj.insert("temp_cleanup_error".into(), json!(cleanup_err));
        }
        Ok(out)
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
        let token = playtime_local::Token::generate()?.expose().to_owned();
        let tmp_path = std::env::temp_dir().join(format!("playtime-spacewars-shot-{token}.png"));
        let args = vec![
            "--socket".to_owned(),
            socket.display().to_string(),
            "screenshot".to_owned(),
            tmp_path.display().to_string(),
        ];
        let res = run_cli_command(spacewars_cli, &args, deadline, cancel).await;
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
        &self,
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
        let mut args = vec!["--socket".to_owned(), socket.display().to_string()];
        args.extend(sub_args.iter().map(|s| (*s).to_owned()));
        let mut out = run_cli_command(spacewars_cli, &args, deadline, cancel).await;
        match sim_kind {
            "clock_state" => compact_clock_state_response(&mut out),
            "clock_events" => compact_clock_events_response(&mut out),
            _ => {}
        }
        Ok(out)
    }

    async fn tool_ui_wait(
        &self,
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
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        Ok(run_cli_command(spacewars_cli, &full, deadline, cancel).await)
    }

    async fn tool_clock_wait(
        &self,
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
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        let mut out = run_cli_command(spacewars_cli, &full, deadline, cancel).await;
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
        if let Some(scenario) = args.get("scenario").and_then(Value::as_str) {
            sub_args.push("--scenario".into());
            sub_args.push(scenario.into());
        }
        if let Some(actor) = args.get("actor").and_then(Value::as_str) {
            sub_args.push("--actor".into());
            sub_args.push(actor.into());
        }
        if let Some(posture) = args.get("posture").and_then(Value::as_str) {
            sub_args.push("--posture".into());
            sub_args.push(posture.into());
        }
        if let Some(controller) = args.get("controller").and_then(Value::as_str) {
            sub_args.push("--controller".into());
            sub_args.push(controller.into());
        }
        if let Some(brain) = args.get("brain").and_then(Value::as_str) {
            sub_args.push("--brain".into());
            sub_args.push(brain.into());
        }
        if let Some(event) = args.get("event").and_then(Value::as_str) {
            sub_args.push("--event".into());
            sub_args.push(event.into());
        }
        if args.get("event_idle").and_then(Value::as_bool) == Some(true) {
            sub_args.push("--event-idle".into());
        }
        if let Some(owner) = args.get("planet_owner").and_then(Value::as_str) {
            sub_args.push("--planet-owner".into());
            sub_args.push(owner.into());
        }
        if let Some(match_over) = args.get("match_over").and_then(Value::as_bool) {
            sub_args.push("--match-over".into());
            sub_args.push(if match_over { "true" } else { "false" }.into());
        }
        if let Some(lease_id) = args.get("lease_id").and_then(Value::as_u64) {
            sub_args.push("--lease-id".into());
            sub_args.push(lease_id.to_string());
        }
        if let Some(lease_status) = args.get("lease_status").and_then(Value::as_str) {
            sub_args.push("--lease-status".into());
            sub_args.push(lease_status.into());
        }
        if let Some(tick_after) = args.get("tick_after").and_then(Value::as_u64) {
            sub_args.push("--tick-after".into());
            sub_args.push(tick_after.to_string());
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
            sim.sim_tick += 60;
            sim.prune_expired_speech();
            if let Some(target_status) = args.get("lease_status").and_then(Value::as_str) {
                let target_actor = args.get("actor").and_then(Value::as_str);
                let target_id = args.get("lease_id").and_then(Value::as_u64);
                for (id, lease) in &mut sim.leases {
                    let actor_ok = target_actor.is_none_or(|p| {
                        id == p || id.strip_prefix(p).is_some_and(|r| r.starts_with(':'))
                    });
                    let id_ok = target_id.is_none_or(|want| lease.lease_id == want);
                    if actor_ok && id_ok {
                        lease.status = target_status.to_owned();
                    }
                }
            }
            if args.get("event_idle").and_then(Value::as_bool) == Some(true) {
                sim.clock_lifecycle = "idle".into();
                sim.clock_event = None;
                sim.clock_phase = None;
                sim.duck_present = false;
                sim.crow_count = 0;
            }
            return Ok(json!({
                "ok": true,
                "source": "simulated",
                "matched": true,
                "data": sim.scene_state_json(),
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
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        Ok(run_cli_command(spacewars_cli, &full, deadline, cancel).await)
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
        let mut full = vec!["--socket".to_owned(), socket.display().to_string()];
        full.extend(sub_args);
        let mut out = run_cli_command(spacewars_cli, &full, deadline, cancel).await;
        if matches!(
            name,
            "spacewars_clock_trigger" | "spacewars_clock_message" | "spacewars_clock_presents"
        ) {
            compact_clock_state_response(&mut out);
        }
        Ok(out)
    }

    async fn tool_training_queue_list(
        &self,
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
        let mut args = vec![
            "queue".to_owned(),
            "list".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ];
        if let Some(remote) = training_remote {
            args.push("--remote".into());
            args.push(remote.clone());
        }
        let mut out = run_cli_command(engine_agent, &args, deadline, cancel).await;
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
        &self,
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
        Ok(run_cli_command(engine_agent, &args, deadline, cancel).await)
    }

    async fn tool_training_run_inspect(
        &self,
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
        Ok(run_cli_command(engine_agent, &cli_args, deadline, cancel).await)
    }

    async fn tool_training_brain_list(
        &self,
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
        let mut out = run_cli_command(engine_agent, &cli_args, deadline, cancel).await;
        if let Some(obj) = out.as_object_mut()
            && obj
                .get("data")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            && training_remote.is_some()
        {
            obj.insert(
                "note".into(),
                json!("Local workstation C3 brain library is empty; brains promoted on the remote trainer are stored on the remote host."),
            );
        }
        Ok(out)
    }

    async fn tool_training_analyze(
        &self,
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
        let mut out = run_cli_command(engine_agent, &cli_args, deadline, cancel).await;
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
        let mut full = sub_args;
        if let Some(remote) = training_remote {
            let insert_at = full.len().min(2);
            full.insert(insert_at, remote.clone());
            full.insert(insert_at, "--remote".into());
        }
        Ok(run_cli_command(engine_agent, &full, deadline, cancel).await)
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

    pub async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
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
                    "state": sim.scene_state_json(),
                }
            })
        }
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

/// Sends `SIGTERM` to the entire child process group, waits briefly for clean
/// teardown, then escalates to `SIGKILL` on the whole process group and bounds
/// reaping. Returns `true` if exit could not be confirmed within the grace window.
async fn terminate_process_group(
    child: &mut tokio::process::Child,
    #[cfg(unix)] pgid: Option<rustix::process::Pid>,
) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Signal, kill_process_group};
        if let Some(pgid) = pgid {
            let _ = kill_process_group(pgid, Signal::TERM);
            if tokio::time::timeout(Duration::from_millis(200), child.wait())
                .await
                .is_ok()
            {
                return false;
            }
            let _ = kill_process_group(pgid, Signal::KILL);
        } else {
            let _ = child.kill().await;
        }
        tokio::time::timeout(Duration::from_millis(200), child.wait())
            .await
            .is_err()
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill().await;
        tokio::time::timeout(Duration::from_millis(200), child.wait())
            .await
            .is_err()
    }
}

async fn run_cli_command(
    program: &Path,
    args: &[String],
    deadline: Instant,
    cancel: CancellationToken,
) -> Value {
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    run_cli_command_os(program, &os_args, deadline, cancel).await
}

async fn run_cli_command_os(
    program: &Path,
    args: &[OsString],
    deadline: Instant,
    cancel: CancellationToken,
) -> Value {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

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

    // Leave a 10s safety margin before Playtime's hard command_seconds deadline so
    // slow CLI invocations (such as heavy remote NES analysis) return a clean
    // tool error instead of stopping the turn as infrastructure_failure.
    let soft_deadline = deadline
        .checked_sub(Duration::from_secs(10))
        .filter(|d| *d > Instant::now() + Duration::from_secs(1))
        .unwrap_or(deadline);
    let mut timed_out = false;
    let mut cleanup_uncertain = false;
    let wait_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            cleanup_uncertain = terminate_process_group(&mut child, #[cfg(unix)] pgid).await;
            Err("command cancelled".to_owned())
        }
        _ = tokio::time::sleep_until(soft_deadline) => {
            cleanup_uncertain = terminate_process_group(&mut child, #[cfg(unix)] pgid).await;
            timed_out = true;
            Err("command timed out".to_owned())
        }
        status = child.wait() => status.map_err(|e| format!("wait failed: {e}")),
    };

    // Bound pipe reader joins so a lingering grandchild holding an inherited fd
    // can never stall cancellation or timeout recovery past our deadline.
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
        Ok(status) => {
            let code = status.code().unwrap_or(-1);
            let parsed_json =
                (!stdout_str.is_empty()).then(|| serde_json::from_str::<Value>(&stdout_str).ok());
            if status.success() {
                let mut obj = serde_json::Map::new();
                obj.insert("ok".into(), json!(true));
                obj.insert("exit_code".into(), json!(code));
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

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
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
                    arguments: json!({"actor": "clock.duck"}),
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

        // 3. Live thin pass-through via fake engine-client binary (verifying temp script cleanup + missing film_dir guard + N2 check_ready).
        let fake_client = dir.join("fake-engine-client.sh");
        let argv_log = dir.join("argv.log");
        let script_path_log = dir.join("script-path.log");
        fs::write(
            &fake_client,
            format!(
                "#!/usr/bin/env bash\n\
                 echo \"$*\" > {:?}\n\
                 if [[ \"$1\" == \"--film-schema\" ]]; then\n\
                   echo '{{\"schema_version\":1,\"example\":{{\"title\":\"Ex\"}}}}'\n\
                 elif [[ \"$1\" == \"--film-validate\" ]]; then\n\
                   echo \"$2\" > {:?}\n\
                   echo 'OK: validated'\n\
                 elif [[ \"$1\" == \"--film\" ]]; then\n\
                   echo \"$2\" > {:?}\n\
                   test -f \"$2\" || exit 2\n\
                   echo '{{\"schema_version\":1,\"ok\":true,\"output_path\":\"/tmp/fake.mp4\"}}'\n\
                 else\n\
                   exit 1\n\
                 fi\n",
                argv_log.to_string_lossy(),
                script_path_log.to_string_lossy(),
                script_path_log.to_string_lossy(),
            ),
        )
        .unwrap();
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

        // B2 regression: timeout terminates entire process group (including inherited-pipe grandchild) promptly.
        let sleeper = dir.join("fake-sleeper.sh");
        fs::write(&sleeper, "#!/usr/bin/env bash\nsleep 5 &\nwait\n").unwrap();
        fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let timeout_res = run_cli_command_os(
            &sleeper,
            &[],
            Instant::now() + Duration::from_millis(120),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(timeout_res["ok"], false);
        assert_eq!(timeout_res["timed_out"], true);
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "process-group timeout must not wait for 5s grandchild (took {:?})",
            started.elapsed()
        );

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

        let Outcome::Tool(schema_res) = live_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_film_play".into(),
                    arguments: json!({"get_schema": true}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected schema outcome");
        };
        assert_eq!(schema_res["ok"], true);
        assert_eq!(schema_res["data"]["schema_version"], 1);

        let Outcome::Tool(film_res) = live_ws
            .execute_tool(
                &ToolRequest {
                    name: "spacewars_film_play".into(),
                    arguments: json!({
                        "script": {
                            "title": "Live Test",
                            "beats": [{"type": "hold", "seconds": 1.0}]
                        },
                        "fps": 60,
                        "no_narration": true
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected film outcome");
        };
        assert_eq!(film_res["ok"], true);
        assert_eq!(film_res["data"]["output_path"], "/tmp/fake.mp4");
        let logged_argv = fs::read_to_string(&argv_log).unwrap();
        assert!(logged_argv.contains("--film-dir"));
        assert!(logged_argv.contains("--film-json"));
        assert!(logged_argv.contains("--film-fps 60"));
        assert!(logged_argv.contains("--film-no-narration"));
        let temp_script = PathBuf::from(fs::read_to_string(&script_path_log).unwrap().trim());
        assert!(
            !temp_script.exists(),
            "temp cue-sheet JSON must be deleted after engine-client returns"
        );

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
}
