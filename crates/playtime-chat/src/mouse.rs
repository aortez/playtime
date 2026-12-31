//! Embodied Mouse rover adapter (`ToolProfile::MouseV1`) for Playtime's
//! compacting chat harness. Supports both live HTTP supervision against
//! `moused` and a deterministic in-process simulated rover for repeatable
//! multimodal experiments.

// draw and landmarks are the portable Mouse renderer, versioned here so a
// standalone Playtime checkout can run the offline missions. See docs/mouse.md.
mod console_viz;
mod contact;
#[cfg(test)]
mod contract_tests;
mod draw;
mod inspection;
mod landmarks;
pub mod memory;
mod oled_viz;
mod sim;
mod spatial;
mod survey;
mod views;
use crate::{Result, runtime::Effects};
use landmarks::{Landmark, MapPose, Point, SpatialMap};
use playtime_engine::{Effect, EffectKind, ImageAttachment, Outcome, ToolRequest};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub const PROFILE: &str = "mouse-rover-v1";
const MAX_NOTES_BYTES: usize = 16 * 1024;
// Match moused's cable-safe pan limits for commands and simulated exposures.
const PAN_MIN_DEG: f64 = -90.0;
const PAN_MAX_DEG: f64 = 90.0;
const TILT_MIN_DEG: f64 = -20.0;
const TILT_MAX_DEG: f64 = 45.0;
const STEP_DIST_MIN_M: f64 = 0.05;
const STEP_DIST_MAX_M: f64 = 0.25;
const STEP_REVERSE_MAX_M: f64 = 0.20;
const STEP_ANGLE_MIN_DEG: f64 = -90.0;
const STEP_ANGLE_MAX_DEG: f64 = 90.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CameraMount {
    Fixed,
    PanTilt,
    Unknown,
}

impl CameraMount {
    fn from_status(status: &Value) -> Self {
        match status["hardware"]["camera"]["mount"].as_str() {
            Some("fixed") => Self::Fixed,
            Some("pan_tilt") => Self::PanTilt,
            _ => Self::Unknown,
        }
    }

    fn require_gimbal(self) -> Result<()> {
        match self {
            Self::PanTilt => Ok(()),
            Self::Fixed => Err("Fixed front camera. Use look with no arguments.".into()),
            Self::Unknown => Err("Camera mount unavailable. Use look with no arguments.".into()),
        }
    }

    fn gimbal(self, status: &Value) -> Option<&Value> {
        (self == Self::PanTilt).then_some(&status["motion"]["gimbal"])
    }
}

#[derive(Clone, Debug)]
pub struct SimMouseConfig {
    pub fixed_camera: bool,
    pub charging: bool,
    pub tether_state: String,
    pub battery_v: f64,
    pub forward_clearance_m: f64,
}

impl Default for SimMouseConfig {
    fn default() -> Self {
        Self {
            fixed_camera: false,
            charging: true,
            tether_state: "connected".into(),
            battery_v: 12.18,
            forward_clearance_m: 0.72,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArenaCameraSource {
    /// Disabled (`--arena-cam off` or default for `--mouse-sim`).
    Disabled,
    /// Auto-detect local `mouse-arena` helper (`MOUSE_ARENA_BIN`, `PATH`, `~/.local/bin/mouse-arena`).
    Auto,
    /// Fetch from a local loopback HTTP bridge (`mouse-desktop`), serving `GET /status` and
    /// `GET /arena.jpg?fresh=1`.
    BridgeUrl(String),
    /// Invoke an explicit local helper binary via `<cmd> --snap <tmp.jpg>`.
    Command(PathBuf),
}

fn normalize_arena_bridge_url(raw: &str) -> Result<(String, reqwest::Client)> {
    use std::net::{IpAddr, SocketAddr};

    let trimmed = raw.trim();
    let parsed = reqwest::Url::parse(trimmed)?;
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "arena camera bridge URL must be a plain loopback http://127.0.0.1:<port> URL".into(),
        );
    }
    let Some(host) = parsed.host_str() else {
        return Err(
            "arena camera bridge URL must be a plain loopback http://127.0.0.1:<port> URL".into(),
        );
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .http1_only()
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_millis(1500));
    if host.eq_ignore_ascii_case("localhost") {
        // Pin `localhost` strictly to IPv4 loopback so /etc/hosts or DNS can never redirect off-host.
        builder = builder.resolve(host, SocketAddr::from(([127, 0, 0, 1], port)));
    } else {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let ip: IpAddr = bare.parse().map_err(
            |_| "arena camera bridge URL must be a plain loopback http://127.0.0.1:<port> URL",
        )?;
        if !ip.is_loopback() {
            return Err(
                "arena camera bridge URL must be a plain loopback http://127.0.0.1:<port> URL"
                    .into(),
            );
        }
    }
    let client = builder.build()?;
    let normalized = trimmed
        .trim_end_matches('/')
        .trim_end_matches("/arena.jpg")
        .trim_end_matches('/')
        .to_owned();
    Ok((normalized, client))
}

impl ArenaCameraSource {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("arena camera source must not be empty".into());
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" | "false" => return Ok(Self::Disabled),
            "auto" => return Ok(Self::Auto),
            _ => {}
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let (normalized, _) = normalize_arena_bridge_url(trimmed)?;
            return Ok(Self::BridgeUrl(normalized));
        }
        Ok(Self::Command(PathBuf::from(trimmed)))
    }
}

const ARENA_MAX_DIM_PX: u32 = 1280;
const ARENA_DECODE_MAX_DIM_PX: u32 = 8192;
const ARENA_DECODE_MAX_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ARENA_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ARENA_DIAG_BYTES: usize = 4096;
const ARENA_FETCH_MAX_TIMEOUT: Duration = Duration::from_secs(12);
const ARENA_STATUS_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const ARENA_POSE_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_arena_camera_cmd() -> Option<PathBuf> {
    if let Some(override_bin) = std::env::var_os("MOUSE_ARENA_BIN")
        && !override_bin.is_empty()
    {
        let p = PathBuf::from(override_bin);
        return is_executable_file(&p).then_some(p);
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("mouse-arena");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".local/bin/mouse-arena");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn encode_arena_jpeg_bounded(img: &image::DynamicImage) -> Result<(Vec<u8>, u32, u32)> {
    let max_bytes = playtime_engine::media::MAX_IMAGE_BYTES;
    for max_dim in [ARENA_MAX_DIM_PX, 960, 640] {
        let resized = if img.width() > max_dim || img.height() > max_dim {
            img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
        } else {
            img.clone()
        };
        let rgb = resized.to_rgb8();
        let (w, h) = (rgb.width(), rgb.height());
        for quality in [85u8, 72, 58, 45] {
            let mut out = Vec::with_capacity(96 * 1024);
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
            encoder
                .encode(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
                .map_err(|e| format!("failed to encode arena JPEG: {e}"))?;
            if out.len() <= max_bytes {
                return Ok((out, w, h));
            }
        }
    }
    Err(format!(
        "arena camera image could not be compressed within {} bytes",
        max_bytes
    )
    .into())
}

fn prepare_arena_jpeg(raw: Vec<u8>) -> Result<(Vec<u8>, u32, u32)> {
    if raw.is_empty() {
        return Err("arena camera returned empty image".into());
    }
    if raw.len() > MAX_ARENA_IMAGE_BYTES {
        return Err(format!(
            "arena camera image too large ({} bytes > {})",
            raw.len(),
            MAX_ARENA_IMAGE_BYTES
        )
        .into());
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&raw))
        .with_guessed_format()
        .map_err(|e| format!("failed reading arena image format: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(ARENA_DECODE_MAX_DIM_PX);
    limits.max_image_height = Some(ARENA_DECODE_MAX_DIM_PX);
    limits.max_alloc = Some(ARENA_DECODE_MAX_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("invalid or corrupt arena camera image: {e}"))?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return Err("arena camera image has zero dimensions".into());
    }
    if raw.starts_with(&[0xFF, 0xD8])
        && w <= ARENA_MAX_DIM_PX
        && h <= ARENA_MAX_DIM_PX
        && raw.len() <= playtime_engine::media::MAX_IMAGE_BYTES
    {
        return Ok((raw, w, h));
    }
    encode_arena_jpeg_bounded(&decoded)
}

async fn read_bounded_http_bytes(
    resp: &mut reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(format!("HTTP body exceeds {max_bytes} byte limit").into());
    }
    let mut buf = Vec::with_capacity(
        resp.content_length()
            .map(|n| (n as usize).min(max_bytes).min(256 * 1024))
            .unwrap_or(4096.min(max_bytes)),
    );
    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("mouse tool cancelled or deadline expired".into());
        }
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("mouse tool cancelled".into()),
            _ = tokio::time::sleep_until(deadline) => return Err("mouse tool deadline expired".into()),
            res = resp.chunk() => res.map_err(|e| format!("failed reading HTTP body: {e}"))?,
        };
        let Some(bytes) = chunk else {
            break;
        };
        if buf.len().saturating_add(bytes.len()) > max_bytes {
            return Err(format!("HTTP body exceeds {max_bytes} byte limit").into());
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(buf)
}

async fn read_bounded_diag_text(
    resp: &mut reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<String> {
    let mut buf = Vec::new();
    let diag_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
    while buf.len() < max_bytes {
        if cancel.is_cancelled() {
            return Err("mouse tool cancelled".into());
        }
        if Instant::now() >= deadline {
            return Err("mouse tool deadline expired".into());
        }
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("mouse tool cancelled".into()),
            _ = tokio::time::sleep_until(diag_deadline) => break,
            res = resp.chunk() => match res {
                Ok(Some(c)) => c,
                Ok(None) | Err(_) => break,
            },
        };
        let take = (max_bytes - buf.len()).min(chunk.len());
        buf.extend_from_slice(&chunk[..take]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(unix)]
fn arena_pgid_alive(raw_pgid: i32) -> bool {
    let Some(pgid) = rustix::process::Pid::from_raw(raw_pgid) else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process_group(pgid),
        Err(rustix::io::Errno::SRCH)
    )
}

async fn terminate_arena_helper_group(
    child: &mut tokio::process::Child,
    pgid: Option<i32>,
    grace_term: bool,
) -> bool {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        let pid_opt = pgid.and_then(Pid::from_raw);
        if let Some(p) = pid_opt {
            if grace_term {
                let _ = kill_process_group(p, Signal::TERM);
                let _ = tokio::time::timeout(Duration::from_millis(120), child.wait()).await;
            }
            let _ = kill_process_group(p, Signal::KILL);
        } else {
            let _ = child.kill().await;
        }
        let reaped = matches!(
            tokio::time::timeout(Duration::from_millis(250), child.wait()).await,
            Ok(Ok(_))
        );
        if let Some(raw) = pgid {
            let wait_until = Instant::now() + Duration::from_millis(250);
            while arena_pgid_alive(raw) && Instant::now() < wait_until {
                if let Some(p) = Pid::from_raw(raw) {
                    let _ = kill_process_group(p, Signal::KILL);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            reaped && !arena_pgid_alive(raw)
        } else {
            reaped
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pgid, grace_term);
        let _ = child.kill().await;
        matches!(
            tokio::time::timeout(Duration::from_millis(250), child.wait()).await,
            Ok(Ok(_))
        )
    }
}

#[derive(Clone, Debug)]
pub enum MouseTarget {
    Live { base_url: String },
    Simulated(SimMouseConfig),
}

#[derive(Clone, Debug)]
struct SimState {
    camera_mount: CameraMount,
    charging: bool,
    tether_state: String,
    battery_v: f64,
    forward_clearance_m: f64,
    screen_y: f64,
    sectors: [Option<f64>; 24],
    pan_deg: f64,
    tilt_deg: f64,
    pose: MapPose,
    trail: Vec<Point>,
    pins: Vec<Landmark>,
    cells: Vec<u8>,
    revision: u64,
    steps_executed: u64,
    frame_id: u64,
    frames: Vec<sim::Exposure>,
    inspection: inspection::Inspection,
    pose_uncertain: bool,
    console_page: String,
    console_bl: u8,
    console_vol: u8,
    console_override: Option<Value>,
    console_override_expires_at: Option<Instant>,
    console_canvas: Option<Value>,
    console_canvas_expires_at: Option<Instant>,
    console_next_canvas_id: u32,
}

impl SimState {
    fn expire_console(&mut self, now: Instant) {
        if self
            .console_override_expires_at
            .is_some_and(|exp| now >= exp)
        {
            self.console_override = None;
            self.console_override_expires_at = None;
        }
        if self.console_canvas_expires_at.is_some_and(|exp| now >= exp) {
            self.console_canvas = None;
            self.console_canvas_expires_at = None;
            if self.console_page == "canvas" {
                self.console_page = "face".into();
            }
        }
    }

    fn effective_console_view(&self, now: Instant) -> (String, Option<Value>, Option<Value>) {
        let active_override = self.console_override.as_ref().and_then(|ov| {
            if self
                .console_override_expires_at
                .is_some_and(|exp| now >= exp)
            {
                None
            } else {
                let mut ov = ov.clone();
                if let Some(exp) = self.console_override_expires_at
                    && let Some(obj) = ov.as_object_mut()
                {
                    let rem = exp.saturating_duration_since(now).as_secs_f64();
                    obj.insert("expires_in_s".into(), json!(round1(rem)));
                }
                Some(ov)
            }
        });
        let canvas_expired = self.console_canvas_expires_at.is_some_and(|exp| now >= exp);
        let active_canvas = self.console_canvas.as_ref().and_then(|cv| {
            if canvas_expired {
                None
            } else {
                let mut cv = cv.clone();
                if let Some(exp) = self.console_canvas_expires_at
                    && let Some(obj) = cv.as_object_mut()
                {
                    let rem = exp.saturating_duration_since(now).as_secs_f64();
                    obj.insert("expires_in_s".into(), json!(round1(rem)));
                }
                Some(cv)
            }
        });
        let eff_page = if canvas_expired && self.console_page == "canvas" {
            "face".to_owned()
        } else {
            self.console_page.clone()
        };
        (eff_page, active_override, active_canvas)
    }

    fn apply_console_page(&mut self, page: &str) {
        self.console_page = page.to_owned();
        if page != "canvas"
            && let Some(obj) = self.console_canvas.as_mut().and_then(Value::as_object_mut)
        {
            obj.insert("show".into(), json!(false));
        }
    }
}

enum ConsoleActivityJob {
    Frame {
        payload: Value,
    },
    RoamRefresh {
        title: String,
        subtitle: String,
        ttl_s: f64,
    },
}

struct ConsoleActivitySlot {
    latest: std::sync::Mutex<Option<ConsoleActivityJob>>,
    notify: tokio::sync::Notify,
}

struct ConsoleActivityWorker {
    slot: Arc<ConsoleActivitySlot>,
    cancel: CancellationToken,
    task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ConsoleActivityWorker {
    fn new() -> Self {
        Self {
            slot: Arc::new(ConsoleActivitySlot {
                latest: std::sync::Mutex::new(None),
                notify: tokio::sync::Notify::new(),
            }),
            cancel: CancellationToken::new(),
            task: std::sync::Mutex::new(None),
        }
    }
}

impl Drop for ConsoleActivityWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Ok(mut g) = self.task.lock()
            && let Some(handle) = g.take()
        {
            handle.abort();
        }
    }
}

type CachedSceneCell = Arc<std::sync::Mutex<Option<(Option<u64>, SpatialMap)>>>;

pub struct MouseWorkspace {
    target: MouseTarget,
    http: Option<reqwest::Client>,
    arena_cam: ArenaCameraSource,
    arena_http: Option<reqwest::Client>,
    lingering_arena_helpers: Vec<(Option<i32>, PathBuf)>,
    sim: Option<SimState>,
    allow_motion: bool,
    notes_path: PathBuf,
    memory_path: Option<PathBuf>,
    scratchpad: Option<crate::scratchpad::Scratchpad>,
    scratchpad_enabled: bool,
    oled_supported: bool,
    console_supported: bool,
    console_canvas_supported: std::sync::atomic::AtomicBool,
    motion_dispatched: bool,
    last_live_map_epoch: Option<u64>,
    last_map_epoch_seen: Arc<std::sync::Mutex<Option<u64>>>,
    last_scene: CachedSceneCell,
    last_live_pose: Arc<std::sync::Mutex<Option<MapPose>>>,
    console_activity: ConsoleActivityWorker,
    mission: String,
    recent: std::collections::VecDeque<Value>,
    views: views::ViewStore,
    offered: Option<SpatialMap>,
}

pub(super) enum LivePostOutcome {
    Rejected(Value),
    Accepted { status: u16, body: Value },
}

fn format_rejected_motion(status: u16, raw: &[u8]) -> Value {
    let reason = serde_json::from_slice::<Value>(raw).unwrap_or_default();
    let mut rejected = json!({
        "ok": false,
        "vetoed": true,
        "reason": "supervisor_rejected",
        "status": status,
        "error": reason["error"],
    });
    if let Some(plan) = reason.get("plan").filter(|v| !v.is_null()) {
        rejected["plan"] = plan.clone();
    }
    rejected
}

impl MouseWorkspace {
    pub fn open(target: MouseTarget, allow_motion: bool, notes_path: PathBuf) -> Result<Self> {
        let (target, http, sim) = match target {
            MouseTarget::Live { base_url } => {
                let normalized = normalize_rover_url(&base_url)?;
                let client = build_rover_http_client(&normalized)?;
                (
                    MouseTarget::Live {
                        base_url: normalized,
                    },
                    Some(client),
                    None,
                )
            }
            MouseTarget::Simulated(cfg) => {
                let mut state = SimState {
                    camera_mount: if cfg.fixed_camera {
                        CameraMount::Fixed
                    } else {
                        CameraMount::PanTilt
                    },
                    charging: cfg.charging,
                    tether_state: cfg.tether_state.clone(),
                    battery_v: cfg.battery_v,
                    forward_clearance_m: cfg.forward_clearance_m,
                    screen_y: cfg.forward_clearance_m,
                    sectors: [None; 24],
                    pan_deg: 0.0,
                    tilt_deg: 0.0,
                    pose: MapPose::default(),
                    trail: vec![Point::default()],
                    pins: vec![],
                    cells: vec![],
                    revision: 1,
                    steps_executed: 0,
                    frame_id: 0,
                    frames: vec![],
                    inspection: Default::default(),
                    pose_uncertain: false,
                    console_page: "face".into(),
                    console_bl: 85,
                    console_vol: 70,
                    console_override: None,
                    console_override_expires_at: None,
                    console_canvas: None,
                    console_canvas_expires_at: None,
                    console_next_canvas_id: 1,
                };
                state.scan();
                (MouseTarget::Simulated(cfg), None, Some(state))
            }
        };
        let recent = load_persisted_experience(&notes_path);
        let views = views::ViewStore::load_for_notes(&notes_path);
        let arena_cam = match target {
            MouseTarget::Live { .. } => ArenaCameraSource::Auto,
            MouseTarget::Simulated(_) => ArenaCameraSource::Disabled,
        };
        Ok(Self {
            target,
            http,
            arena_cam,
            arena_http: None,
            lingering_arena_helpers: Vec::new(),
            sim,
            allow_motion,
            notes_path,
            memory_path: None,
            scratchpad: None,
            scratchpad_enabled: false,
            oled_supported: false,
            console_supported: false,
            console_canvas_supported: std::sync::atomic::AtomicBool::new(false),
            motion_dispatched: false,
            last_live_map_epoch: None,
            last_map_epoch_seen: Arc::new(std::sync::Mutex::new(None)),
            last_scene: Arc::new(std::sync::Mutex::new(None)),
            last_live_pose: Arc::new(std::sync::Mutex::new(None)),
            console_activity: ConsoleActivityWorker::new(),
            mission: String::new(),
            recent,
            views,
            offered: None,
        })
    }

    pub fn with_memory_file(mut self, memory_path: Option<PathBuf>) -> Self {
        self.memory_path = memory_path;
        self
    }

    pub fn with_arena_camera(mut self, source: ArenaCameraSource) -> Result<Self> {
        match source {
            ArenaCameraSource::BridgeUrl(ref raw_url) => {
                let (normalized, client) = normalize_arena_bridge_url(raw_url)?;
                self.arena_http = Some(client);
                self.arena_cam = ArenaCameraSource::BridgeUrl(normalized);
            }
            other => {
                self.arena_http = None;
                self.arena_cam = other;
            }
        }
        Ok(self)
    }

    async fn arena_camera_available(
        &self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<bool> {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("mouse tool cancelled or deadline expired".into());
        }
        match &self.arena_cam {
            ArenaCameraSource::Disabled => Ok(false),
            ArenaCameraSource::Auto => Ok(resolve_arena_camera_cmd().is_some()),
            ArenaCameraSource::Command(path) => Ok(is_executable_file(path)),
            ArenaCameraSource::BridgeUrl(base) => {
                let Some(client) = &self.arena_http else {
                    return Ok(false);
                };
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err("mouse tool deadline expired".into());
                };
                let probe_deadline = Instant::now() + rem.min(ARENA_STATUS_PROBE_TIMEOUT);
                let url = format!("{base}/status");
                let req = client
                    .get(&url)
                    .timeout(rem.min(ARENA_STATUS_PROBE_TIMEOUT))
                    .send();
                let mut resp = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("mouse tool cancelled".into()),
                    _ = tokio::time::sleep_until(deadline) => return Err("mouse tool deadline expired".into()),
                    res = req => match res {
                        Ok(r) if r.status().is_success() => r,
                        _ => return Ok(false),
                    },
                };
                let body = match read_bounded_http_bytes(
                    &mut resp,
                    MAX_ARENA_DIAG_BYTES,
                    probe_deadline.min(deadline),
                    &cancel,
                )
                .await
                {
                    Ok(b) => b,
                    Err(_) if cancel.is_cancelled() => return Err("mouse tool cancelled".into()),
                    Err(_) if Instant::now() >= deadline => {
                        return Err("mouse tool deadline expired".into());
                    }
                    Err(_) => return Ok(false),
                };
                Ok(serde_json::from_slice::<Value>(&body)
                    .map(|v| v["available"] == true && v["enabled"] == true)
                    .unwrap_or(false))
            }
        }
    }

    pub fn with_scratchpad(mut self, scratchpad: Option<crate::scratchpad::Scratchpad>) -> Self {
        self.scratchpad_enabled = scratchpad.is_some();
        self.scratchpad = scratchpad;
        self
    }

    /// Record scratchpad availability for fingerprint/inventory matching during
    /// read-only session listing without creating scratch directories on disk.
    pub fn with_scratchpad_enabled(mut self, enabled: bool) -> Self {
        self.scratchpad_enabled = enabled;
        self
    }

    pub(super) fn publish_scratch_bytes(&self, rel: &str, bytes: &[u8]) {
        if let Some(scratch) = &self.scratchpad {
            let _ = scratch.publish_input_bytes(rel, bytes);
        }
    }

    pub(super) fn publish_scratch_json(&self, rel: &str, value: &Value) {
        if let Some(scratch) = &self.scratchpad {
            let _ = scratch.publish_input_json(rel, value);
        }
    }

    pub fn set_mission(&mut self, prompt: &str) {
        self.mission = prompt.chars().take(1024).collect();
    }

    pub fn binding(&self) -> Value {
        let mut target = match &self.target {
            MouseTarget::Live { base_url } => json!({"kind": "live", "base_url": base_url}),
            MouseTarget::Simulated(cfg) => json!({
                "kind": "simulated",
                "charging": cfg.charging,
                "tether_state": cfg.tether_state,
                "battery_v": cfg.battery_v,
                "forward_clearance_m": cfg.forward_clearance_m,
            }),
        };
        if self
            .sim
            .as_ref()
            .is_some_and(|sim| sim.camera_mount == CameraMount::Fixed)
        {
            target["camera_mount"] = json!(CameraMount::Fixed);
        }
        json!({
            "profile": PROFILE,
            "target": target,
            "notes_path": self.notes_path,
        })
    }

    pub fn inventory(&self) -> String {
        let mode = match &self.target {
            MouseTarget::Live { base_url } => format!("Live Mouse rover at {base_url}."),
            MouseTarget::Simulated(cfg) if cfg.fixed_camera => {
                "Simulated Mouse rover with a fixed front camera.".into()
            }
            MouseTarget::Simulated(_) => "Simulated Mouse rover.".into(),
        };
        let scratch_hint = if self.scratchpad_enabled {
            " Sandboxed Python 3 scratchpad enabled (/scratch RW, /in RO sensor snapshots)."
        } else {
            ""
        };
        format!(
            "{mode} Operator toggles motion_armed live; call get_vitals before wheel moves. Notes: {}.{scratch_hint}",
            self.notes_path.display()
        )
    }

    pub fn target_label(&self) -> String {
        match &self.target {
            MouseTarget::Live { base_url } => format!("live ({base_url})"),
            MouseTarget::Simulated(cfg) => format!(
                "simulated ({}{})",
                if cfg.charging {
                    "charging"
                } else {
                    "unplugged"
                },
                if cfg.fixed_camera {
                    ", fixed camera"
                } else {
                    ""
                }
            ),
        }
    }

    fn update_console_capabilities(&self, status: &Value) {
        if let Some(capable) = status["console"]["canvas_capable"].as_bool() {
            self.console_canvas_supported
                .store(capable, std::sync::atomic::Ordering::Relaxed);
        } else if status
            .get("console")
            .is_some_and(|c| c.is_null() || c["enabled"] == false || c["connected"] == false)
        {
            self.console_canvas_supported
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn record_status_world_frame(&self, status: &Value) {
        let pose = survey::parse_status_pose_opt(status);
        if let Ok(mut g) = self.last_live_pose.lock() {
            *g = pose;
        }
        if let Some(ep) = status.pointer("/world/map_epoch").and_then(Value::as_u64) {
            let changed = if let Ok(mut eg) = self.last_map_epoch_seen.lock() {
                let c = eg.is_some_and(|prev| prev != ep);
                *eg = Some(ep);
                c
            } else {
                false
            };
            if changed && let Ok(mut sg) = self.last_scene.lock() {
                *sg = None;
            }
        }
    }

    async fn check_ready(&mut self, deadline: Instant, cancel: CancellationToken) -> Result<()> {
        match &self.target {
            MouseTarget::Live { .. } => {
                let status = self
                    .live_get_json("/status", deadline, cancel.clone())
                    .await?;
                if status.get("oled").is_some_and(Value::is_object) {
                    self.oled_supported = true;
                }
                if status["console"]["enabled"] == true {
                    self.console_supported = true;
                }
                self.update_console_capabilities(&status);
                self.record_status_world_frame(&status);
                if is_standby_status(&status) {
                    // Best-effort wake when moused entered idle USB standby, then wait
                    // briefly for LiDAR/ToF/camera streams to resume before Turn 1 tools run.
                    let _ = self
                        .live_post_json("/wake", None, deadline, cancel.clone())
                        .await;
                    let wake_deadline = deadline.min(Instant::now() + Duration::from_secs(6));
                    let has_front_depth = status["hardware"]["front_depth"]["enabled"] == true;
                    loop {
                        if cancel.is_cancelled() || Instant::now() >= wake_deadline {
                            break;
                        }
                        if bounded(wake_deadline, &cancel, async {
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            Ok(())
                        })
                        .await
                        .is_err()
                        {
                            break;
                        }
                        let Ok(cur) = self
                            .live_get_json("/status", wake_deadline, cancel.clone())
                            .await
                        else {
                            continue;
                        };
                        if cur["console"]["enabled"] == true {
                            self.console_supported = true;
                        }
                        self.update_console_capabilities(&cur);
                        self.record_status_world_frame(&cur);
                        let lidar_ready = cur["motion"]["lidar"]["forward_clearance_m"].is_number();
                        if !is_standby_status(&cur) && lidar_ready {
                            if !has_front_depth {
                                break;
                            }
                            if let Ok(terrain) = self
                                .live_get_json("/terrain", wake_deadline, cancel.clone())
                                .await
                                && terrain["summary"]["state"].as_str() == Some("observed")
                            {
                                break;
                            }
                        }
                    }
                }
                Ok(())
            }
            MouseTarget::Simulated(_) => Ok(()),
        }
    }

    async fn live_get_json(
        &self,
        path: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let bytes = self.live_get_bytes(path, deadline, cancel).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn live_get_bytes(
        &self,
        path: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let MouseTarget::Live { base_url } = &self.target else {
            return Err("live_get_bytes called in simulated mode".into());
        };
        let client = self.http.as_ref().ok_or("missing HTTP client")?;
        let url = format!("{base_url}{path}");
        let mut attempt = 0u8;
        loop {
            let fut = async {
                let resp = client.get(&url).send().await?;
                let status = resp.status();
                let body = resp.bytes().await?;
                if !status.is_success() {
                    return Err(format!("GET {path} returned HTTP {status}").into());
                }
                Ok::<Vec<u8>, crate::Error>(body.to_vec())
            };
            match bounded(deadline, &cancel, fut).await {
                Ok(bytes) => return Ok(bytes),
                Err(err) => {
                    // Retry idempotent GET up to twice on transient transport/connect/timeout errors
                    // (never retry POST motion requests or HTTP 4xx/5xx error statuses).
                    let retryable = attempt < 2
                        && !cancel.is_cancelled()
                        && deadline.saturating_duration_since(Instant::now())
                            > Duration::from_millis(350)
                        && err.downcast_ref::<reqwest::Error>().is_some_and(|re| {
                            re.is_connect() || re.is_request() || re.is_body() || re.is_timeout()
                        });
                    if retryable {
                        attempt += 1;
                        let _ = bounded(deadline, &cancel, async {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Ok(())
                        })
                        .await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    pub(super) async fn live_post_motion(
        &mut self,
        path: &str,
        payload: &Value,
        is_dry_run: bool,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<LivePostOutcome> {
        let MouseTarget::Live { base_url } = &self.target else {
            return Err("live_post_motion called in simulated mode".into());
        };
        let client = self.http.as_ref().ok_or("missing HTTP client")?;
        let url = format!("{base_url}{path}");
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("mouse tool cancelled or deadline expired".into());
        }
        if !is_dry_run {
            self.motion_dispatched = true;
        }
        let send_fut = async {
            Ok::<reqwest::Response, crate::Error>(client.post(&url).json(payload).send().await?)
        };
        let mut resp = bounded(deadline, &cancel, send_fut).await?;
        let status = resp.status();
        if status.is_client_error() {
            // Headers already confirm the supervisor declined this request; clear dispatch
            // responsibility ONLY when this request acquired it (never let a rejected read-only
            // dry_run clear an earlier unresolved motion_dispatched flag!).
            if !is_dry_run {
                self.motion_dispatched = false;
            }
            const MAX_REJECT_BODY_BYTES: usize = 8192;
            let mut raw = Vec::new();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let budget = remaining.min(Duration::from_millis(250));
            if !budget.is_zero() && !cancel.is_cancelled() {
                let read_body = async {
                    while let Ok(Some(chunk)) = resp.chunk().await {
                        let take =
                            (MAX_REJECT_BODY_BYTES.saturating_sub(raw.len())).min(chunk.len());
                        raw.extend_from_slice(&chunk[..take]);
                        if raw.len() >= MAX_REJECT_BODY_BYTES {
                            break;
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {}
                    _ = tokio::time::timeout(budget, read_body) => {}
                }
            }
            return Ok(LivePostOutcome::Rejected(format_rejected_motion(
                status.as_u16(),
                &raw,
            )));
        }
        if is_dry_run && status.as_u16() == 202 {
            // HTTP 202 on a preview indicates unexpected live motion acceptance. Retain emergency
            // cleanup responsibility immediately before awaiting any body.
            self.motion_dispatched = true;
            return Err(format!(
                "supervisor returned HTTP 202 (live motion accepted) on {path} dry_run; stopping motion"
            )
            .into());
        }
        let text = bounded(deadline, &cancel, async {
            Ok::<String, crate::Error>(resp.text().await?)
        })
        .await?;
        if !status.is_success() {
            return Err(format!("POST {path} returned HTTP {status}: {text}").into());
        }
        let body = serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text}));
        Ok(LivePostOutcome::Accepted {
            status: status.as_u16(),
            body,
        })
    }

    async fn live_post_json(
        &self,
        path: &str,
        payload: Option<&Value>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let MouseTarget::Live { base_url } = &self.target else {
            return Err("live_post_json called in simulated mode".into());
        };
        let client = self.http.as_ref().ok_or("missing HTTP client")?;
        let url = format!("{base_url}{path}");
        let fut = async {
            let mut req = client.post(&url);
            if let Some(body) = payload {
                req = req.json(body);
            }
            let resp = req.send().await?;
            let status = resp.status();
            let text = resp.text().await?;
            if !status.is_success() {
                return Err(format!("POST {path} returned HTTP {status}: {text}").into());
            }
            Ok::<Value, crate::Error>(
                serde_json::from_str(&text).unwrap_or_else(|_| json!({"raw": text})),
            )
        };
        bounded(deadline, &cancel, fut).await
    }

    async fn fetch_vitals(&self, deadline: Instant, cancel: CancellationToken) -> Result<Value> {
        self.fetch_vitals_inner(false, false, false, deadline, cancel)
            .await
    }

    async fn fetch_vitals_inner(
        &self,
        record_snapshot: bool,
        include_terrain: bool,
        include_arena: bool,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        match (&self.target, &self.sim) {
            (MouseTarget::Live { .. }, _) => {
                let status = self
                    .live_get_json("/status", deadline, cancel.clone())
                    .await?;
                let mount = CameraMount::from_status(&status);
                let gimbal = mount.gimbal(&status);
                let charging_estimate = status["power"]["state"].as_str().unwrap_or("unknown");
                let tether_state = status["power"]["tether_state"]
                    .as_str()
                    .unwrap_or("unknown");
                let tether_source = status["power"]["tether_source"]
                    .as_str()
                    .unwrap_or("unknown");
                let on_charger = matches!(charging_estimate, "charging" | "full");
                let lift_latched = status["motion"]["lift_latched"]
                    .as_bool()
                    .or_else(|| status["console"]["lift_latched"].as_bool())
                    .unwrap_or(false);
                let lift_hold_active = status["console"]["lift_hold_active"]
                    .as_bool()
                    .unwrap_or(false);
                let lift_event_id = status["motion"]["lift_event_id"]
                    .as_u64()
                    .or_else(|| status["console"]["lift_event_id"].as_u64());
                let motion_mode = status["motion"]["mode"].as_str().unwrap_or("idle");
                let roam_active = status["motion"]["roam"]["active"]
                    .as_bool()
                    .unwrap_or(false);
                let l_mps = status["last_telemetry"]["l_mps"].as_f64();
                let r_mps = status["last_telemetry"]["r_mps"].as_f64();
                let cmd_l = status["motion"]["cmd_left_mps"].as_f64();
                let cmd_r = status["motion"]["cmd_right_mps"].as_f64();
                let moving_now = motion_mode != "idle"
                    || roam_active
                    || l_mps.is_some_and(|v| v.abs() > 0.01)
                    || r_mps.is_some_and(|v| v.abs() > 0.01)
                    || cmd_l.is_some_and(|v| v.abs() > 0.01)
                    || cmd_r.is_some_and(|v| v.abs() > 0.01);
                let mut out = json!({
                    "ok": true,
                    "source": "live",
                    "battery_v": status["power"]["v_volts"],
                    "battery_level": status["power"]["level"],
                    "charging_estimate": charging_estimate,
                    "charging_estimate_note": "inferred from voltage trend, not a direct charger-current sensor",
                    "tether_state": tether_state,
                    "tether_source": tether_source,
                    "bus_load_w": status["esp32"]["power_w"],
                    "bus_load_a": status["esp32"]["current_a"],
                    "bus_load_note": "electrical load consumption on the DC-DC branch, not battery charging current",
                    "cycle_duration_s": status["power"]["cycle_duration_s"],
                    "cycle_load_wh": status["power"]["cycle_wh"],
                    "cycle_load_ah": status["power"]["cycle_ah"],
                    "cpu_temp_c": status["host"]["cpu_temp_c"],
                    "camera_mount": mount,
                    "projection_calibrated":status["hardware"]["camera"]["projection_calibrated"],
                    "sensor_rig":status["hardware"]["sensor_rig"],
                    "encoder_wheels":status["hardware"]["encoder_wheels"],
                    "gimbal_pan_deg": gimbal.map(|g| &g["pan_deg"]),
                    "gimbal_tilt_deg": gimbal.map(|g| &g["tilt_deg"]),
                    "forward_clearance_m": status["motion"]["lidar"]["forward_clearance_m"],
                    "forward_coverage_ok": status["motion"]["lidar"]["forward_coverage_ok"],
                    "reflex_veto": status["motion"]["lidar"]["reflex_veto"],
                    "motion_mode": status["motion"]["mode"],
                    "moving_now": moving_now,
                    "roam_active": roam_active,
                    "motion_armed": self.allow_motion && status["motion"]["motion_enabled"] == true && tether_state == "disconnected" && !on_charger && !lift_latched && !lift_hold_active,
                    "allow_motion_flag": self.allow_motion,
                });
                if include_arena {
                    out["arena_camera_available"] = json!(
                        self.arena_camera_available(deadline, cancel.clone())
                            .await?
                    );
                }
                if lift_latched {
                    out["lift_latched"] = json!(true);
                    if let Some(id) = lift_event_id {
                        out["lift_event_id"] = json!(id);
                    }
                }
                if lift_hold_active {
                    out["lift_hold_active"] = json!(true);
                }
                if status["hardware"]["camera"]["projection_calibrated"] == true
                    && let Some(fov) = status["hardware"]["camera"]["horizontal_fov_deg"]
                        .as_f64()
                        .filter(|v| v.is_finite() && (1.0..180.0).contains(v))
                {
                    out["horizontal_fov_deg"] = json!(fov);
                }
                if let Some(cam_profile) = compact_camera_profile(&status) {
                    out["camera_profile"] = cam_profile;
                }
                if let Some(identity) = compact_hardware_identity(&status, mount) {
                    out["identity"] = identity;
                }
                if let Some(host) = compact_host_telemetry(&status) {
                    out["host"] = host;
                }
                if let Some(acoustic) = compact_acoustic_telemetry(&status) {
                    out["acoustic"] = acoustic;
                }
                self.update_console_capabilities(&status);
                self.record_status_world_frame(&status);
                if let Some(console) = compact_console_telemetry(&status) {
                    out["console"] = console;
                }
                if let Some(front_depth) = compact_front_depth_capability(&status) {
                    out["front_depth"] = front_depth;
                }
                if let Some(rear_depth) = compact_rear_depth_capability(&status) {
                    out["rear_depth"] = rear_depth;
                }
                if let (Some(l), Some(r)) = (l_mps, r_mps) {
                    out["wheel_speed_mps"] = json!({"left": l, "right": r});
                }
                if let (Some(l), Some(r)) = (cmd_l, cmd_r) {
                    out["commanded_wheel_mps"] = json!({"left": l, "right": r});
                }
                if let (Some(odl), Some(odr)) = (
                    status["last_telemetry"]["odl_cm"].as_f64(),
                    status["last_telemetry"]["odr_cm"].as_f64(),
                ) {
                    out["odometer_cm"] = json!({"left": odl, "right": odr});
                }
                let ticks_l = status["last_telemetry"]["el_ticks"]
                    .as_i64()
                    .or_else(|| status["esp32"]["ticks_l"].as_i64());
                let ticks_r = status["last_telemetry"]["er_ticks"]
                    .as_i64()
                    .or_else(|| status["esp32"]["ticks_r"].as_i64());
                if let (Some(tl), Some(tr)) = (ticks_l, ticks_r) {
                    out["encoder_ticks"] = json!({"left": tl, "right": tr});
                }
                if let Some(step) = status["motion"]["last_step"].as_object()
                    && let Some(summary) = compact_step_summary(step)
                {
                    out["last_step"] = summary;
                }
                if let Some(recent_steps) = compact_recent_steps(&status["motion"]) {
                    out["recent_steps"] = recent_steps;
                }
                if let Some(world) = status.get("world").filter(|v| v.is_object()) {
                    out["world"] = compact_world_summary(world);
                }
                if let Some(roam) = status["motion"]["roam"].as_object() {
                    let mut summary = json!({
                        "active": roam.get("active"),
                        "id": roam.get("id"),
                        "mode": roam.get("mode"),
                        "distance_m": roam.get("distance_m"),
                        "elapsed_s": roam.get("elapsed_s"),
                        "duration_s": roam.get("duration_s"),
                        "escaping": roam.get("escaping"),
                        "last_stop_reason": roam.get("last_stop_reason"),
                    });
                    if let Some(obj) = summary.as_object_mut() {
                        obj.retain(|_, v| !v.is_null());
                    }
                    if !summary.as_object().is_none_or(serde_json::Map::is_empty) {
                        out["last_roam"] = summary;
                    }
                }
                for (dst, src) in [
                    ("soc_pct", &status["power"]["soc_pct"]),
                    ("remaining_wh", &status["power"]["remaining_wh"]),
                    ("remaining_minutes", &status["power"]["remaining_minutes"]),
                    ("soc_calibrated", &status["power"]["soc_calibrated"]),
                    ("esp32_fw", &status["esp32"]["fw"]),
                    ("ina219_overflow", &status["esp32"]["ina219_overflow"]),
                    ("active_step_id", &status["motion"]["active_step_id"]),
                    ("active_move", &status["motion"]["active_move"]),
                    ("last_stop_reason", &status["motion"]["last_stop_reason"]),
                    ("connected_clients", &status["clients"]),
                ] {
                    if !src.is_null() {
                        out[dst] = src.clone();
                    }
                }
                let snap = VitalsMotionSnapshot::from_status(&status);
                if snap.has_motion_counters()
                    && let Some(state_path) = self.vitals_state_path()
                {
                    if let Some(prev) = VitalsMotionSnapshot::load(&state_path)
                        && let Some(delta) = snap.delta_since(&prev, self.allow_motion)
                    {
                        out["motion_since_last_check"] = delta;
                    }
                    if record_snapshot {
                        snap.save(&state_path);
                    }
                }
                if include_terrain {
                    match self
                        .live_get_json("/terrain", deadline, cancel.clone())
                        .await
                    {
                        Ok(terrain) => {
                            self.publish_scratch_json("terrain.json", &terrain);
                            out["front_terrain"] = compact_terrain_telemetry(&terrain);
                        }
                        Err(err) => {
                            let err_val = json!({
                                "ok": false,
                                "error": err.to_string(),
                            });
                            self.publish_scratch_json("terrain.json", &err_val);
                            out["front_terrain"] = err_val;
                        }
                    }
                    if status["hardware"]["rear_depth"]["enabled"] == true {
                        match self.live_get_json("/terrain/rear", deadline, cancel).await {
                            Ok(rear) => {
                                self.publish_scratch_json("rear_terrain.json", &rear);
                                out["rear_terrain"] = compact_rear_terrain_telemetry(&rear);
                            }
                            Err(err) => {
                                let err_val = json!({
                                    "ok": false,
                                    "available": false,
                                    "error": err.to_string(),
                                });
                                self.publish_scratch_json("rear_terrain.json", &err_val);
                                out["rear_terrain"] = err_val;
                            }
                        }
                    }
                }
                fit_vitals_to_budget(&mut out);
                self.publish_scratch_json("vitals.json", &out);
                Ok(out)
            }
            (MouseTarget::Simulated(_), Some(sim)) => {
                let charging_estimate = if sim.charging {
                    "charging"
                } else {
                    "discharging"
                };
                let now = Instant::now();
                let (eff_page, active_override, active_canvas) = sim.effective_console_view(now);
                let mut sim_console = json!({
                    "connected": true,
                    "session_ready": true,
                    "canvas_capable": true,
                    "page": eff_page,
                    "backlight_pct": sim.console_bl,
                    "lift_latched": false,
                    "lift_hold_active": false,
                });
                if let Some(ov) = active_override {
                    sim_console["override"] = ov;
                }
                if let Some(cv) = active_canvas {
                    sim_console["canvas"] = cv;
                }
                let mut out = json!({
                    "ok": true,
                    "source": "simulated",
                    "battery_v": sim.battery_v,
                    "battery_level": "ok",
                    "charging_estimate": charging_estimate,
                    "charging_estimate_note": "inferred from voltage trend, not a direct charger-current sensor",
                    "tether_state": sim.tether_state,
                    "tether_source": "simulated",
                    "bus_load_w": 5.6,
                    "bus_load_a": 0.46,
                    "bus_load_note": "electrical load consumption on the DC-DC branch, not battery charging current",
                    "cycle_duration_s": 1200,
                    "cycle_load_wh": 1.85,
                    "cycle_load_ah": 0.15,
                    "cpu_temp_c": 46.5,
                    "camera_mount":sim.camera_mount,
                    "gimbal_pan_deg": (sim.camera_mount == CameraMount::PanTilt).then_some(sim.pan_deg),
                    "gimbal_tilt_deg": (sim.camera_mount == CameraMount::PanTilt).then_some(sim.tilt_deg),
                    "forward_clearance_m": sim.forward_clearance_m,
                    "forward_coverage_ok": true,
                    "reflex_veto": sim.forward_clearance_m < 0.25,
                    "motion_mode": "idle",
                    "moving_now": false,
                    "motion_armed": self.allow_motion && sim.tether_state == "disconnected" && !sim.charging,
                    "allow_motion_flag": self.allow_motion,
                    "console": sim_console,
                });
                if include_arena {
                    out["arena_camera_available"] = json!(
                        self.arena_camera_available(deadline, cancel.clone())
                            .await?
                    );
                }
                if sim.pose_uncertain {
                    out["world"] = json!({
                        "pose_uncertain": true,
                        "pose_uncertain_reason": "console_lift",
                    });
                }
                self.publish_scratch_json("vitals.json", &out);
                Ok(out)
            }
            _ => Err("inconsistent mouse workspace state".into()),
        }
    }

    fn vitals_state_path(&self) -> Option<PathBuf> {
        let parent = self
            .notes_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())?;
        Some(parent.join("mouse-vitals-state.json"))
    }

    fn experience_state_path(&self) -> Option<PathBuf> {
        experience_path_for_notes(&self.notes_path)
    }

    pub(super) fn save_experience(&self) {
        let Some(path) = self.experience_state_path() else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let items: Vec<&Value> = self.recent.iter().collect();
        if let Ok(bytes) = serde_json::to_vec(&items) {
            let _ = write_atomic(&path, &bytes);
        }
    }

    pub(super) fn save_tool_image(&self, sha256: &str, ext: &str, bytes: &[u8]) {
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

    async fn point_camera(
        &self,
        pan: Option<f64>,
        tilt: Option<f64>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<(CameraMount, Option<(f64, f64)>, u64, Option<f64>, MapPose)> {
        let status = self
            .live_get_json("/status", deadline, cancel.clone())
            .await?;
        let mount = CameraMount::from_status(&status);
        let world_pose = survey::parse_status_pose(&status);
        let forward_clearance_m = status["motion"]["lidar"]["forward_clearance_m"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 1000.0).round() / 1000.0);
        if pan.is_none() && tilt.is_none() {
            let pose = mount.gimbal(&status).and_then(|g| gimbal_pose(g).ok());
            return Ok((mount, pose, 0, forward_clearance_m, world_pose));
        }
        mount.require_gimbal()?;
        let old = gimbal_pose(&status["motion"])?;
        let cmd = json!({"pan_deg":pan.unwrap_or(old.0).clamp(PAN_MIN_DEG,PAN_MAX_DEG),
                        "tilt_deg":tilt.unwrap_or(old.1).clamp(TILT_MIN_DEG,TILT_MAX_DEG)});
        let resp = self
            .live_post_json("/gimbal", Some(&cmd), deadline, cancel.clone())
            .await?;
        let pos = gimbal_pose(&resp)?;
        let ms = settle_ms(old, pos, resp["estimated_settle_ms"].as_u64());
        if ms > 10000 {
            return Err("invalid gimbal settle estimate".into());
        }
        bounded(deadline, &cancel, async {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        })
        .await?;
        Ok((mount, Some(pos), ms, forward_clearance_m, world_pose))
    }

    // The first JPEG can be from the stream cache, even once the servo is still.
    // Also tolerate brief HTTP 503 warm-up responses while the camera restarts after USB standby.
    async fn fresh_frame(&self, deadline: Instant, cancel: CancellationToken) -> Result<Vec<u8>> {
        let MouseTarget::Live { base_url } = &self.target else {
            return Err("camera requires live target".into());
        };
        let client = self.http.as_ref().ok_or("missing HTTP client")?;
        bounded(deadline, &cancel, async {
            let mut previous = None;
            let mut ok_frames = 0usize;
            for _ in 0..14 {
                let resp = client
                    .get(format!("{base_url}/snapshot.jpg"))
                    .send()
                    .await?;
                if resp.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                }
                let resp = resp.error_for_status()?;
                let seq = resp
                    .headers()
                    .get("x-frame-seq")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok());
                let bytes = resp.bytes().await?;
                ok_frames += 1;
                if ok_frames > 1
                    && (previous.is_none() || seq.zip(previous).is_some_and(|(a, b)| a > b))
                {
                    if jpeg_dimensions(&bytes).is_none() {
                        return Err("invalid camera JPEG".into());
                    }
                    return Ok(bytes.to_vec());
                }
                previous = previous.or(seq);
                if ok_frames >= 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(90)).await;
            }
            if ok_frames == 0 {
                Err("camera unavailable (HTTP 503) after settling".into())
            } else {
                Err("camera returned a stale frame after settling".into())
            }
        })
        .await
    }

    async fn capture_view(
        &mut self,
        pan_deg: Option<f64>,
        tilt_deg: Option<f64>,
        source_tag: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<(Value, ImageAttachment)> {
        match &self.target {
            MouseTarget::Live { .. } => {
                let (mount, pose, wait_ms, forward_clearance_m, mut view_pose) = self
                    .point_camera(pan_deg, tilt_deg, deadline, cancel.clone())
                    .await?;
                if let Some((pan, _)) = pose {
                    view_pose.heading_deg = (view_pose.heading_deg + pan).rem_euclid(360.0);
                }
                let jpeg = self.fresh_frame(deadline, cancel).await?;
                let (w, h) = jpeg_dimensions(&jpeg)
                    .map(|(w, h)| (Some(w), Some(h)))
                    .unwrap_or((None, None));
                let label = match pose {
                    Some((pan, tilt)) => format!("pan={pan:+.0}deg tilt={tilt:+.0}deg"),
                    None if mount == CameraMount::Fixed => "Fixed front camera".into(),
                    None => "Current camera view".into(),
                };
                let img =
                    ImageAttachment::from_bytes("image/jpeg", &jpeg, w, h, Some(label.clone()))
                        .map_err(|e| e.0)?;
                self.save_tool_image(&img.sha256, "jpg", &jpeg);
                let view_id = self.views.record(
                    source_tag,
                    view_pose,
                    forward_clearance_m,
                    "image/jpeg",
                    "jpg",
                    w,
                    h,
                    img.sha256.clone(),
                    label,
                );
                self.views.save_for_notes(&self.notes_path);
                let mut meta = json!({
                    "ok": true,
                    "source": "live",
                    "view_id": view_id,
                    "camera_mount": mount,
                    "pan_deg": pose.map(|p| p.0),
                    "tilt_deg": pose.map(|p| p.1),
                    "settle_ms":wait_ms,
                    "width": w,
                    "height": h,
                    "bytes": jpeg.len(),
                    "sha256": img.sha256,
                });
                if let Some(clr) = forward_clearance_m {
                    meta["forward_clearance_m"] = json!(clr);
                }
                self.publish_scratch_bytes("latest_camera.jpg", &jpeg);
                self.publish_scratch_json("latest_camera.json", &meta);
                Ok((meta, img))
            }
            MouseTarget::Simulated(_) => {
                let (mut meta, img, png_copy, view_pose, forward_clearance_m, label) = {
                    let sim = self.sim.as_mut().ok_or("missing simulated rover state")?;
                    if pan_deg.is_some() || tilt_deg.is_some() {
                        sim.camera_mount.require_gimbal()?;
                    }
                    if let Some(p) = pan_deg {
                        sim.pan_deg = p.clamp(PAN_MIN_DEG, PAN_MAX_DEG);
                    }
                    if let Some(t) = tilt_deg {
                        sim.tilt_deg = t.clamp(TILT_MIN_DEG, TILT_MAX_DEG);
                    }
                    let pan = sim.pan_deg;
                    let tilt = sim.tilt_deg;
                    let frame = sim.optics();
                    let png = sim.camera(frame)?;
                    sim.frame_id += 1;
                    let id = sim.frame_id;
                    let movable = sim.camera_mount == CameraMount::PanTilt;
                    let label = if movable {
                        format!("sim pan={pan:+.0}deg tilt={tilt:+.0}deg frame_id={id}")
                    } else {
                        format!("sim fixed forward frame_id={id}")
                    };
                    let img = ImageAttachment::from_bytes(
                        "image/png",
                        &png,
                        Some(sim::CAM_W),
                        Some(sim::CAM_H),
                        Some(label.clone()),
                    )
                    .map_err(|e| e.0)?;
                    let pixels = tiny_skia::Pixmap::decode_png(&png)?;
                    let edges = sim.inspection.observe(id, frame, &pixels);
                    let (raw_mm, kind_strs) = sim.depth_frame();
                    let forward_zones_m =
                        survey::forward_zones_from_sim(raw_mm, kind_strs, &sim.sectors);
                    let mut meta = json!({
                        "ok": true,
                        "source": "simulated",
                        "frame_id":id,
                        "floor_edges_px":edges,
                        "camera_mount":sim.camera_mount,
                        "pan_deg": movable.then_some(pan),
                        "tilt_deg": movable.then_some(tilt),
                        "width": sim::CAM_W,
                        "height": sim::CAM_H,
                        "bytes": png.len(),
                        "sha256": img.sha256,
                    });
                    if let Some(zones) = forward_zones_m {
                        meta["forward_zones_m"] = zones;
                    }
                    let mut view_pose = sim.pose;
                    if movable {
                        view_pose.heading_deg = (view_pose.heading_deg + pan).rem_euclid(360.0);
                    }
                    let forward_clearance_m = Some(sim.forward_clearance_m);
                    let png_copy = png.clone();
                    sim.frames.push(sim::Exposure { id, frame, png });
                    (meta, img, png_copy, view_pose, forward_clearance_m, label)
                };
                self.save_tool_image(&img.sha256, "png", &png_copy);
                let view_id = self.views.record(
                    source_tag,
                    view_pose,
                    forward_clearance_m,
                    "image/png",
                    "png",
                    Some(sim::CAM_W),
                    Some(sim::CAM_H),
                    img.sha256.clone(),
                    label,
                );
                self.views.save_for_notes(&self.notes_path);
                meta["view_id"] = json!(view_id);
                self.publish_scratch_bytes("latest_camera.png", &png_copy);
                self.publish_scratch_json("latest_camera.json", &meta);
                Ok((meta, img))
            }
        }
    }

    async fn tool_look_arena(
        &mut self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("mouse tool cancelled or deadline expired".into());
        }
        let raw_bytes: Vec<u8> = match &self.arena_cam {
            ArenaCameraSource::Disabled => {
                return Ok(Outcome::Tool(json!({
                    "ok": false,
                    "reason": "arena_camera_disabled",
                    "error": "Arena camera is disabled by operator; use onboard look and sensors."
                })));
            }
            ArenaCameraSource::BridgeUrl(base) => {
                let Some(client) = &self.arena_http else {
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "reason": "arena_camera_unavailable",
                        "error": "Arena camera HTTP client unavailable."
                    })));
                };
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err("mouse tool deadline expired".into());
                };
                let req_deadline = Instant::now() + rem.min(ARENA_FETCH_MAX_TIMEOUT);
                let url = format!("{base}/arena.jpg?fresh=1");
                let req = client
                    .get(&url)
                    .timeout(rem.min(ARENA_FETCH_MAX_TIMEOUT))
                    .send();
                let mut resp = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("mouse tool cancelled".into()),
                    _ = tokio::time::sleep_until(req_deadline) => {
                        if Instant::now() >= deadline {
                            return Err("mouse tool deadline expired".into());
                        }
                        return Ok(Outcome::Tool(json!({
                            "ok": false,
                            "reason": "arena_camera_unavailable",
                            "error": "Arena camera capture timed out."
                        })));
                    }
                    res = req => match res {
                        Ok(r) => r,
                        Err(err) => {
                            if cancel.is_cancelled() || Instant::now() >= deadline {
                                return Err("mouse tool cancelled or deadline expired".into());
                            }
                            return Ok(Outcome::Tool(json!({
                                "ok": false,
                                "reason": "arena_camera_unavailable",
                                "error": format!("Arena camera bridge unreachable: {err}")
                            })));
                        }
                    },
                };
                let status = resp.status();
                if status == reqwest::StatusCode::FORBIDDEN {
                    let body =
                        read_bounded_diag_text(&mut resp, MAX_ARENA_DIAG_BYTES, deadline, &cancel)
                            .await?;
                    let msg = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| {
                            "Arena camera is disabled by operator; use onboard look and sensors."
                                .into()
                        });
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "reason": "arena_camera_disabled",
                        "error": msg
                    })));
                }
                if !status.is_success() {
                    let body =
                        read_bounded_diag_text(&mut resp, MAX_ARENA_DIAG_BYTES, deadline, &cancel)
                            .await?;
                    let msg = serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_owned))
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("Arena camera returned HTTP {status}"));
                    return Ok(Outcome::Tool(json!({
                        "ok": false,
                        "reason": "arena_camera_unavailable",
                        "error": msg
                    })));
                }
                read_bounded_http_bytes(
                    &mut resp,
                    MAX_ARENA_IMAGE_BYTES,
                    req_deadline.min(deadline),
                    &cancel,
                )
                .await?
            }
            ArenaCameraSource::Auto | ArenaCameraSource::Command(_) => {
                let cmd_path = match &self.arena_cam {
                    ArenaCameraSource::Auto => match resolve_arena_camera_cmd() {
                        Some(p) => p,
                        None => {
                            return Ok(Outcome::Tool(json!({
                                "ok": false,
                                "reason": "arena_camera_unavailable",
                                "error": "mouse-arena helper not installed on host; use onboard look and sensors."
                            })));
                        }
                    },
                    ArenaCameraSource::Command(p) => {
                        if !is_executable_file(p) {
                            return Ok(Outcome::Tool(json!({
                                "ok": false,
                                "reason": "arena_camera_unavailable",
                                "error": format!("Arena camera helper not executable: {}", p.display())
                            })));
                        }
                        p.clone()
                    }
                    _ => unreachable!(),
                };
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err("mouse tool deadline expired".into());
                };
                let cmd_deadline = Instant::now() + rem.min(ARENA_FETCH_MAX_TIMEOUT);

                static SNAP_SEQ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                let seq = SNAP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let priv_dir = std::env::temp_dir().join(format!(
                    "mouse-arena-snap-{}-{seq}-{nanos}",
                    std::process::id()
                ));
                fs::create_dir_all(&priv_dir)
                    .map_err(|e| format!("failed to create private arena capture dir: {e}"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o700));
                }
                let tmp_path = priv_dir.join("snap.jpg");

                let mut cmd = tokio::process::Command::new(&cmd_path);
                cmd.arg("--snap")
                    .arg(&tmp_path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(unix)]
                cmd.process_group(0);

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = fs::remove_dir_all(&priv_dir);
                        return Err(format!(
                            "failed to spawn arena camera helper {}: {e}",
                            cmd_path.display()
                        )
                        .into());
                    }
                };
                let pgid = child.id().and_then(|id| i32::try_from(id).ok());
                let stderr_pipe = child.stderr.take();
                let stderr_task = tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buf = Vec::new();
                    if let Some(pipe) = stderr_pipe {
                        let mut limited = pipe.take(MAX_ARENA_DIAG_BYTES as u64);
                        let _ = limited.read_to_end(&mut buf).await;
                    }
                    String::from_utf8_lossy(&buf).trim().to_owned()
                });

                enum HelperExit {
                    Done(std::io::Result<std::process::ExitStatus>),
                    Cancelled,
                    TimedOut,
                }
                let exit = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => HelperExit::Cancelled,
                    _ = tokio::time::sleep_until(cmd_deadline) => HelperExit::TimedOut,
                    res = child.wait() => HelperExit::Done(res),
                };

                match exit {
                    HelperExit::Cancelled => {
                        let gone = terminate_arena_helper_group(&mut child, pgid, true).await;
                        stderr_task.abort();
                        if gone {
                            let _ = fs::remove_dir_all(&priv_dir);
                        } else {
                            self.lingering_arena_helpers.push((pgid, priv_dir));
                        }
                        return Err("mouse tool cancelled".into());
                    }
                    HelperExit::TimedOut => {
                        let gone = terminate_arena_helper_group(&mut child, pgid, true).await;
                        stderr_task.abort();
                        if gone {
                            let _ = fs::remove_dir_all(&priv_dir);
                        } else {
                            self.lingering_arena_helpers.push((pgid, priv_dir));
                        }
                        if Instant::now() >= deadline {
                            return Err("mouse tool deadline expired".into());
                        }
                        return Ok(Outcome::Tool(json!({
                            "ok": false,
                            "reason": "arena_camera_unavailable",
                            "error": "Arena camera capture timed out."
                        })));
                    }
                    HelperExit::Done(wait_res) => {
                        // Ensure any background descendant spawned by the helper is terminated
                        // before reading or deleting the capture directory.
                        let mut group_clean = true;
                        #[cfg(unix)]
                        if let Some(raw_pgid) = pgid
                            && arena_pgid_alive(raw_pgid)
                        {
                            group_clean =
                                terminate_arena_helper_group(&mut child, pgid, false).await;
                        }
                        let stderr_text =
                            tokio::time::timeout(Duration::from_millis(100), stderr_task)
                                .await
                                .ok()
                                .and_then(|r| r.ok())
                                .unwrap_or_default();

                        if !group_clean {
                            self.lingering_arena_helpers.push((pgid, priv_dir));
                            return Err("arena camera helper descendant failed to terminate".into());
                        }
                        let status = match wait_res {
                            Ok(s) => s,
                            Err(err) => {
                                let _ = fs::remove_dir_all(&priv_dir);
                                return Ok(Outcome::Tool(json!({
                                    "ok": false,
                                    "reason": "arena_camera_unavailable",
                                    "error": format!("Arena camera helper failed: {err}")
                                })));
                            }
                        };
                        if !status.success() {
                            let _ = fs::remove_dir_all(&priv_dir);
                            let detail = if !stderr_text.is_empty() {
                                stderr_text
                            } else {
                                format!("exit status {status}")
                            };
                            return Ok(Outcome::Tool(json!({
                                "ok": false,
                                "reason": "arena_camera_unavailable",
                                "error": format!("Arena camera capture failed: {detail}")
                            })));
                        }
                        if cancel.is_cancelled() || Instant::now() >= deadline {
                            let _ = fs::remove_dir_all(&priv_dir);
                            return Err("mouse tool cancelled or deadline expired".into());
                        }
                        let read_res = (|| -> Result<Vec<u8>> {
                            let meta = fs::metadata(&tmp_path).map_err(|e| {
                                format!("arena camera helper did not write snapshot file: {e}")
                            })?;
                            if meta.len() > MAX_ARENA_IMAGE_BYTES as u64 {
                                return Err(
                                    "arena camera snapshot exceeds maximum image size".into()
                                );
                            }
                            fs::read(&tmp_path).map_err(|e| {
                                format!("failed to read arena snapshot file: {e}").into()
                            })
                        })();
                        let _ = fs::remove_dir_all(&priv_dir);
                        read_res?
                    }
                }
            }
        };

        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("mouse tool cancelled or deadline expired".into());
        }
        let prep_handle = tokio::task::spawn_blocking(move || prepare_arena_jpeg(raw_bytes));
        let (jpeg, w, h) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("mouse tool cancelled".into()),
            _ = tokio::time::sleep_until(deadline) => return Err("mouse tool deadline expired".into()),
            res = prep_handle => res
                .map_err(|e| format!("arena image processing task failed: {e}"))??,
        };

        // Measure a fresh pose when available so overhead views never persist a stale or fabricated pose.
        let fresh_pose = match &self.target {
            MouseTarget::Simulated(_) => self.sim.as_ref().map(|s| s.pose),
            MouseTarget::Live { .. } => {
                let pose_dl = deadline.min(Instant::now() + ARENA_POSE_PROBE_TIMEOUT);
                match self.live_get_json("/status", pose_dl, cancel.clone()).await {
                    Ok(status) => {
                        self.record_status_world_frame(&status);
                        survey::parse_status_pose_opt(&status)
                    }
                    Err(_) if cancel.is_cancelled() || Instant::now() >= deadline => {
                        return Err("mouse tool cancelled or deadline expired".into());
                    }
                    Err(_) => None,
                }
            }
        };

        // Recheck deadline & cancellation right before mutating persistent caches/views/scratchpad.
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("mouse tool cancelled or deadline expired".into());
        }
        let label = "Overhead arena camera".to_owned();
        let img =
            ImageAttachment::from_bytes("image/jpeg", &jpeg, Some(w), Some(h), Some(label.clone()))
                .map_err(|e| e.0)?;
        self.save_tool_image(&img.sha256, "jpg", &jpeg);
        let view_id = self.views.record_external(
            "look_arena",
            fresh_pose,
            "image/jpeg",
            "jpg",
            Some(w),
            Some(h),
            img.sha256.clone(),
            label,
        );
        self.views.save_for_notes(&self.notes_path);
        let pose_json = fresh_pose
            .map(|p| {
                json!({
                    "x_m": (p.position.x_m * 1000.0).round() / 1000.0,
                    "y_m": (p.position.y_m * 1000.0).round() / 1000.0,
                    "heading_deg": (p.heading_deg * 10.0).round() / 10.0,
                })
            })
            .unwrap_or(Value::Null);
        let meta = json!({
            "ok": true,
            "source": "arena_camera",
            "external_view": true,
            "view_id": view_id,
            "pose": pose_json,
            "width": w,
            "height": h,
            "bytes": jpeg.len(),
            "sha256": img.sha256,
            "note": "External overhead room camera showing Mouse itself (blue LiDAR cap, 4 wheels, front round screen) in the arena."
        });
        self.publish_scratch_bytes("latest_arena.jpg", &jpeg);
        self.publish_scratch_json("latest_arena.json", &meta);
        Ok(Outcome::ToolWithImages {
            result: meta,
            images: vec![img],
        })
    }

    async fn finalize_motion_outcome(
        &mut self,
        mut result: Value,
        look_after: bool,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        if !look_after
            || result["dry_run"] == true
            || result["vetoed"] == true
            || (result["ok"] != true && result["settled"] != true)
        {
            return Ok(Outcome::Tool(result));
        }
        if let Some(sim) = &mut self.sim {
            sim.frames.clear();
        }
        match self
            .capture_view(None, None, "look_after", deadline, cancel)
            .await
        {
            Ok((meta, img)) => {
                let ext = if meta["source"].as_str() == Some("simulated") {
                    "png"
                } else {
                    "jpg"
                };
                let mut digest = json!({
                    "ok": true,
                    "view_id": meta["view_id"],
                    "width": meta["width"],
                    "height": meta["height"],
                    "sha256": meta["sha256"],
                    "ext": ext,
                });
                if let Some(clr) = meta.get("forward_clearance_m").filter(|v| !v.is_null()) {
                    digest["forward_clearance_m"] = clr.clone();
                }
                if let Some(zones) = meta.get("forward_zones_m").filter(|v| !v.is_null()) {
                    digest["forward_zones_m"] = zones.clone();
                }
                if let Some(fid) = meta.get("frame_id").filter(|v| !v.is_null()) {
                    digest["frame_id"] = fid.clone();
                }
                result["look_after"] = digest;
                Ok(Outcome::ToolWithImages {
                    result,
                    images: vec![img],
                })
            }
            Err(err) => {
                result["look_after"] = json!({
                    "ok": false,
                    "error": err.to_string(),
                });
                Ok(Outcome::Tool(result))
            }
        }
    }

    fn tool_recall_view(&self, args: &Value) -> Outcome {
        let view_id = args
            .get("view_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let landmark = args
            .get("landmark")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if view_id.is_some() && landmark.is_some() {
            return Outcome::Tool(json!({
                "ok": false,
                "error": "recall_view accepts either view_id or landmark, not both",
            }));
        }
        let view = if let Some(vid) = view_id {
            match self.views.get_by_id(vid) {
                Some(v) => v,
                None => {
                    return Outcome::Tool(json!({
                        "ok": false,
                        "error": format!("unknown view_id '{vid}'; call recall_view with no args to list saved views"),
                        "total_views": self.views.total_count(),
                    }));
                }
            }
        } else if let Some(lm) = landmark {
            match self.views.get_by_landmark(lm) {
                Some(v) => v,
                None => {
                    return Outcome::Tool(json!({
                        "ok": false,
                        "error": format!("no saved view linked to landmark '{lm}'; link via record_landmark(view_id=\"latest\") or list via recall_view"),
                        "total_views": self.views.total_count(),
                    }));
                }
            }
        } else {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(12)
                .clamp(1, 24) as usize;
            return Outcome::Tool(json!({
                "ok": true,
                "mode": "list",
                "total_views": self.views.total_count(),
                "views": self.views.list_recent(limit),
            }));
        };

        let valid_sha =
            !view.sha256.is_empty() && view.sha256.bytes().all(|b| b.is_ascii_hexdigit());
        let valid_ext = matches!(view.ext.as_str(), "jpg" | "png");
        let Some(parent) = self
            .notes_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        else {
            return Outcome::Tool(json!({
                "ok": false,
                "error": "session image cache unavailable for this workspace",
                "view": view.compact_json(),
            }));
        };
        if !valid_sha || !valid_ext {
            return Outcome::Tool(json!({
                "ok": false,
                "error": "corrupted view image reference",
                "view": view.compact_json(),
            }));
        }
        let path = parent
            .join("tool-images")
            .join(format!("{}.{}", view.sha256, view.ext));
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) => {
                return Outcome::Tool(json!({
                    "ok": false,
                    "error": format!("saved image not found on disk: {err}"),
                    "view": view.compact_json(),
                }));
            }
        };
        let label = format!("Recalled {} ({})", view.view_id, view.label);
        let img = match ImageAttachment::from_bytes(
            &view.media_type,
            &bytes,
            view.width,
            view.height,
            Some(label),
        ) {
            Ok(img) => img,
            Err(e) => {
                return Outcome::Tool(json!({
                    "ok": false,
                    "error": e.0,
                    "view": view.compact_json(),
                }));
            }
        };
        let compact = view.compact_json();
        let mut result = json!({
            "ok": true,
            "mode": "recall",
            "view_id": view.view_id,
            "source": view.source,
            "pose": compact["pose"],
            "label": view.label,
            "width": view.width,
            "height": view.height,
            "sha256": view.sha256,
            "ext": view.ext,
        });
        if let Some(clr) = view.forward_clearance_m {
            result["forward_clearance_m"] = json!((clr * 1000.0).round() / 1000.0);
        }
        if !view.landmarks.is_empty() {
            result["landmarks"] = json!(view.landmarks);
        }
        if let Some(note) = &view.note {
            result["note"] = json!(note);
        }
        if view.map_epoch != self.views.current_map_epoch() {
            result["historical_map_frame"] = json!(true);
        }
        Outcome::ToolWithImages {
            result,
            images: vec![img],
        }
    }

    pub async fn execute_tool(
        &mut self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Outcome {
        if cancel.is_cancelled() || deadline <= Instant::now() {
            return Outcome::Tool(
                json!({"ok":false,"error":"mouse tool cancelled or deadline expired"}),
            );
        }
        if matches!(request.name.as_str(), "look" | "panorama")
            && let Some(sim) = &mut self.sim
        {
            sim.frames.clear();
        }
        let res = match request.name.as_str() {
            "locate_object" => Ok(Outcome::Tool(self.locate_object(&request.arguments))),
            "get_vitals" => {
                let include_terrain = request
                    .arguments
                    .get("include_terrain")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.fetch_vitals_inner(true, include_terrain, true, deadline, cancel)
                    .await
                    .map(Outcome::Tool)
            }
            "look" => {
                let pan = request.arguments.get("pan_deg").and_then(Value::as_f64);
                let tilt = request.arguments.get("tilt_deg").and_then(Value::as_f64);
                self.push_oled_activity("Looking ahead", "curious", deadline, cancel.clone())
                    .await;
                self.capture_view(pan, tilt, "look", deadline, cancel)
                    .await
                    .map(|(meta, img)| Outcome::ToolWithImages {
                        result: meta,
                        images: vec![img],
                    })
            }
            "look_arena" => {
                self.push_oled_activity("Arena check", "curious", deadline, cancel.clone())
                    .await;
                self.tool_look_arena(deadline, cancel).await
            }
            "recall_view" => Ok(self.tool_recall_view(&request.arguments)),
            "panorama" => {
                self.tool_panorama(&request.arguments, deadline, cancel)
                    .await
            }
            "get_map_state" => self
                .tool_map_state(deadline, cancel)
                .await
                .map(Outcome::Tool),
            "get_map_image" => self.map_image(deadline, cancel).await,
            "record_landmark" => self
                .record_landmark(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "move_path" | "navigate_to_viewpoint" => {
                let look_after = request
                    .arguments
                    .get("look_after")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match self.path_tool(request, deadline, cancel.clone()).await {
                    Ok(v) => {
                        self.finalize_motion_outcome(v, look_after, deadline, cancel)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            "goto" => {
                let look_after = request
                    .arguments
                    .get("look_after")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if request.arguments.get("dry_run").and_then(Value::as_bool) != Some(true) {
                    let msg = if request.arguments.get("target").and_then(Value::as_str)
                        == Some("start")
                    {
                        "Backtracking..."
                    } else {
                        "Driving to goal"
                    };
                    self.push_oled_activity(msg, "scurry", deadline, cancel.clone())
                        .await;
                }
                match self
                    .goto_tool(&request.arguments, deadline, cancel.clone())
                    .await
                {
                    Ok(v) => {
                        self.finalize_motion_outcome(v, look_after, deadline, cancel)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            "orbit_landmark" => {
                let look_after = request
                    .arguments
                    .get("look_after")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match self
                    .orbit_tool(&request.arguments, deadline, cancel.clone())
                    .await
                {
                    Ok(v) => {
                        self.finalize_motion_outcome(v, look_after, deadline, cancel)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            "drive_around" => {
                let mode = request
                    .arguments
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("cruise");
                let msg = if mode == "explore" {
                    "Exploring room"
                } else {
                    "Cruising room"
                };
                self.push_oled_activity(msg, "scurry", deadline, cancel.clone())
                    .await;
                self.drive_around_tool(&request.arguments, deadline, cancel)
                    .await
                    .map(Outcome::Tool)
            }
            "survey_from_here" => {
                let msg = if request.arguments.get("angles_deg").is_some() {
                    "Peeking sector..."
                } else {
                    "Surveying 360..."
                };
                self.push_oled_activity(msg, "curious", deadline, cancel.clone())
                    .await;
                self.survey_from_here_tool(&request.arguments, deadline, cancel)
                    .await
            }
            "read_notes" => Ok(Outcome::Tool(self.tool_read_notes())),
            "update_notes" => Ok(Outcome::Tool(self.tool_update_notes(&request.arguments))),
            "memory" => Ok(Outcome::Tool(memory::handle_memory_tool(
                self.memory_path.as_deref(),
                &request.arguments,
            ))),
            "set_display" => self
                .tool_set_display(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "set_console" => self
                .tool_set_console(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "reset_map" => self
                .tool_reset_map(&request.arguments, deadline, cancel)
                .await
                .map(Outcome::Tool),
            "scratch_run" | "scratch_files" => match self.scratchpad.as_mut() {
                Some(scratch) => Ok(scratch.execute_tool(request, deadline, cancel).await),
                None => Ok(Outcome::Tool(json!({
                    "ok": false,
                    "error": "scratchpad is disabled for this session",
                }))),
            },
            "step" => {
                let look_after = request
                    .arguments
                    .get("look_after")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match self
                    .tool_step(&request.arguments, deadline, cancel.clone())
                    .await
                {
                    Ok(v) => {
                        self.finalize_motion_outcome(v, look_after, deadline, cancel)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            "stop" => self.tool_stop(deadline, cancel).await.map(Outcome::Tool),
            "power_off" => Ok(Outcome::Tool(self.tool_power_off(&request.arguments))),
            other => Ok(Outcome::Tool(json!({
                "ok": false,
                "error": format!("unknown mouse tool: {other}"),
            }))),
        };
        // Never retry an ambiguous POST. Attempt a prompt stop even on
        // cancellation. The normal session cleanup will retry a failed stop.
        if self.motion_dispatched
            && res.is_err()
            && matches!(
                request.name.as_str(),
                "move_path"
                    | "step"
                    | "navigate_to_viewpoint"
                    | "goto"
                    | "orbit_landmark"
                    | "drive_around"
                    | "survey_from_here"
            )
        {
            let _ = self.cleanup(Instant::now() + Duration::from_secs(1)).await;
        }
        let outcome = match res {
            Ok(outcome) => outcome,
            Err(error) => Outcome::Tool(json!({
                "ok": false,
                "error": error.to_string(),
            })),
        };
        self.remember(request, &outcome);
        outcome
    }

    async fn tool_panorama(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        // Refuse before entering the sweep, including its recenter-on-error path.
        let mount = match &self.sim {
            Some(sim) => sim.camera_mount,
            None => CameraMount::from_status(
                &self
                    .live_get_json("/status", deadline, cancel.clone())
                    .await?,
            ),
        };
        mount.require_gimbal()?;
        let angles: Vec<f64> = match args.get("angles_deg").and_then(Value::as_array) {
            Some(list) if !list.is_empty() => list
                .iter()
                .take(3)
                .filter_map(Value::as_f64)
                .map(|a| a.clamp(PAN_MIN_DEG, PAN_MAX_DEG))
                .collect(),
            _ => vec![-60.0, 0.0, 60.0],
        };
        if angles.is_empty() {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": "angles_deg must contain 1 to 3 finite numbers",
            })));
        }
        let tilt = args
            .get("tilt_deg")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .clamp(TILT_MIN_DEG, TILT_MAX_DEG);
        let mut frames = Vec::with_capacity(angles.len());
        let mut images = Vec::with_capacity(angles.len());
        let sweep = async {
            for angle in angles {
                let (meta, img) = self
                    .capture_view(
                        Some(angle),
                        Some(tilt),
                        "panorama",
                        deadline,
                        cancel.clone(),
                    )
                    .await?;
                frames.push(meta);
                images.push(img);
            }
            Ok::<(), crate::Error>(())
        }
        .await;
        let centered = if let Some(sim) = &mut self.sim {
            sim.pan_deg = 0.;
            sim.tilt_deg = 0.;
            true
        } else {
            self.point_camera(Some(0.), Some(0.), deadline, cancel)
                .await
                .is_ok()
        };
        sweep?;
        Ok(Outcome::ToolWithImages {
            result: json!({
                "ok": true,
                "frame_count": frames.len(),
                "frames": frames,
                "gimbal_recentered": centered,
            }),
            images,
        })
    }

    async fn tool_map_state(&self, deadline: Instant, cancel: CancellationToken) -> Result<Value> {
        match (&self.target, &self.sim) {
            (MouseTarget::Live { .. }, _) => {
                let status = self.live_get_json("/status", deadline, cancel).await?;
                let mut out = json!({
                    "ok": true,
                    "source": "live",
                    "lidar": status["motion"]["lidar"],
                    "lidar_age_ms": status["motion"]["lidar_age_ms"],
                    "telemetry_age_ms": status["motion"]["telemetry_age_ms"],
                    "camera_mount": CameraMount::from_status(&status),
                    "encoder_wheels": status["hardware"]["encoder_wheels"],
                    "gimbal": CameraMount::from_status(&status).gimbal(&status),
                    "mode": status["motion"]["mode"],
                    "last_step": status["motion"]["last_step"].as_object().map(|s|{
                        let mut ls = json!({
                            "step_id":s.get("step_id"),"move":s.get("move_spec"),"stop_reason":s.get("stop_reason"),
                            "settled":s.get("settled_at_rest"),"travel_cm":s.get("travel_cm"),"gyro_deg":s.get("gyro_deg")
                        });
                        for k in ["nudge_ticks", "path_splices", "replaced_by_step_id"] {
                            if let Some(v) = s.get(k).filter(|v| !v.is_null()) {
                                ls[k] = v.clone();
                            }
                        }
                        ls
                    }),
                    "odometer_cm": {
                        "left": status["last_telemetry"]["odl_cm"],
                        "right": status["last_telemetry"]["odr_cm"],
                    },
                    "encoder_ticks": {
                        "left": status["esp32"]["ticks_l"],
                        "right": status["esp32"]["ticks_r"],
                    },
                });
                for k in [
                    "active_step_id",
                    "active_move",
                    "path_waypoints_remaining",
                    "path_waypoints_total",
                    "path_active_segment",
                    "path_remaining_m",
                    "path_splices",
                    "path_lease_remaining_ms",
                    "roam",
                ] {
                    if let Some(v) = status["motion"].get(k).filter(|v| !v.is_null()) {
                        out[k] = v.clone();
                    }
                }
                if let Some(recent_steps) = compact_recent_steps(&status["motion"]) {
                    out["recent_steps"] = recent_steps;
                }
                if let Some(world) = status.get("world").filter(|v| v.is_object()) {
                    out["world"] = compact_world_summary(world);
                }
                self.publish_scratch_json("map_state.json", &out);
                Ok(out)
            }
            (MouseTarget::Simulated(_), Some(sim)) => {
                let out = json!({
                    "ok": true,
                    "source": "simulated",
                    "pose": sim.pose,
                    "lidar": {
                        "forward_clearance_m": sim.forward_clearance_m,
                        "forward_coverage_ok": true,
                        "reflex_veto": sim.forward_clearance_m < 0.25,
                    },
                    "camera_mount": sim.camera_mount,
                    "gimbal": (sim.camera_mount == CameraMount::PanTilt).then(|| json!({"pan_deg": sim.pan_deg, "tilt_deg": sim.tilt_deg})),
                    "steps_executed": sim.steps_executed,
                    "last_step":self.recent.iter().rev().find(|e|e.get("step_id").is_some()),
                    "trail_summary": spatial::summarize_trail(&sim.trail, &[], false),
                });
                self.publish_scratch_json("map_state.json", &out);
                Ok(out)
            }
            _ => Err("inconsistent mouse workspace state".into()),
        }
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

    async fn tool_step(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if !self.allow_motion {
            return Ok(json!({"ok":false,"reason":"motion_disabled","vetoed":true}));
        }
        let vitals = self.fetch_vitals(deadline, cancel.clone()).await?;
        if let Some(reason) = self.motion_veto(&vitals) {
            return Ok(reason);
        }
        let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
        let move_spec = match kind {
            "forward" => {
                let Some(dist) = args.get("distance_m").and_then(Value::as_f64) else {
                    return Ok(json!({"ok": false, "error": "forward step requires distance_m"}));
                };
                if !dist.is_finite() || !(STEP_DIST_MIN_M..=STEP_DIST_MAX_M).contains(&dist) {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("distance_m must be between {STEP_DIST_MIN_M} and {STEP_DIST_MAX_M}"),
                    }));
                }
                format!("forward:{dist:.3}")
            }
            "reverse" => {
                let Some(dist) = args.get("distance_m").and_then(Value::as_f64) else {
                    return Ok(json!({"ok": false, "error": "reverse step requires distance_m"}));
                };
                if !dist.is_finite() || !(STEP_DIST_MIN_M..=STEP_REVERSE_MAX_M).contains(&dist) {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("reverse distance_m must be between {STEP_DIST_MIN_M} and {STEP_REVERSE_MAX_M}"),
                    }));
                }
                format!("reverse:{dist:.3}")
            }
            "pivot" => {
                let Some(angle) = args.get("angle_deg").and_then(Value::as_f64) else {
                    return Ok(json!({"ok": false, "error": "pivot step requires angle_deg"}));
                };
                if !angle.is_finite()
                    || angle.abs() < 5.0
                    || !(STEP_ANGLE_MIN_DEG..=STEP_ANGLE_MAX_DEG).contains(&angle)
                {
                    return Ok(json!({
                        "ok": false,
                        "error": "angle_deg must be within [-90, -5] or [5, 90]",
                    }));
                }
                format!("pivot:{angle:.1}")
            }
            _ => {
                return Ok(
                    json!({"ok": false, "error": "kind must be 'forward', 'reverse', or 'pivot'"}),
                );
            }
        };

        self.offered = None;
        if let Some(sim) = self.sim.as_mut() {
            if kind == "pivot" {
                return Ok(sim.pivot(args["angle_deg"].as_f64().unwrap()));
            }
            if kind == "reverse" {
                return Ok(sim.reverse(args["distance_m"].as_f64().unwrap()));
            }
            return Ok(sim.follow(&[sim.pose.world(args["distance_m"].as_f64().unwrap(), 0.)]));
        }
        self.dispatch_motion(
            "/step",
            json!({"move":move_spec}),
            false,
            self.cached_live_pose(),
            false,
            deadline,
            cancel,
        )
        .await
    }

    async fn push_oled_activity(
        &self,
        text: &str,
        mood: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) {
        if !matches!(self.target, MouseTarget::Live { .. }) || !self.oled_supported {
            return;
        }
        let short_deadline = deadline.min(Instant::now() + Duration::from_millis(500));
        let payload = json!({
            "text": text,
            "mood": mood,
            "show_header": true,
            "ttl_s": 30.0,
            "source": "activity",
        });
        let _ = self
            .live_post_json("/oled", Some(&payload), short_deadline, cancel)
            .await;
    }

    fn console_canvas_ready(&self) -> bool {
        matches!(self.target, MouseTarget::Live { .. })
            && self
                .console_canvas_supported
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn ensure_console_activity_worker(&self) {
        let MouseTarget::Live { base_url } = &self.target else {
            return;
        };
        let Some(client) = self.http.clone() else {
            return;
        };
        let Ok(mut guard) = self.console_activity.task.lock() else {
            return;
        };
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let slot = Arc::clone(&self.console_activity.slot);
        let cancel = self.console_activity.cancel.clone();
        let base_url = base_url.clone();
        let last_scene = Arc::clone(&self.last_scene);
        let last_live_pose = Arc::clone(&self.last_live_pose);
        let last_epoch = Arc::clone(&self.last_map_epoch_seen);

        let handle = rt.spawn(async move {
            loop {
                let job = {
                    let mut g = match slot.latest.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    g.take()
                };
                let Some(job) = job else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = slot.notify.notified() => continue,
                    }
                };
                let payload = match job {
                    ConsoleActivityJob::Frame { payload } => payload,
                    ConsoleActivityJob::RoamRefresh {
                        title,
                        subtitle,
                        ttl_s,
                    } => {
                        let refreshed = async {
                            let m_resp = client
                                .get(format!("{base_url}/map?cells=1"))
                                .timeout(Duration::from_millis(400))
                                .send()
                                .await
                                .ok()?;
                            if !m_resp.status().is_success() {
                                return None;
                            }
                            let m_val: Value = m_resp.json().await.ok()?;
                            let v_resp = client
                                .get(format!("{base_url}/viewpoints"))
                                .timeout(Duration::from_millis(400))
                                .send()
                                .await
                                .ok()?;
                            if !v_resp.status().is_success() {
                                return None;
                            }
                            let v_val: Value = v_resp.json().await.ok()?;
                            spatial::parse_pi_map_values(m_val, v_val).ok()
                        };
                        let fresh_scene = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            s = refreshed => s,
                        };
                        let scene = if let Some(s) = fresh_scene {
                            let ep = last_epoch.lock().ok().and_then(|g| *g);
                            if let Ok(mut g) = last_scene.lock() {
                                *g = Some((ep, s.clone()));
                            }
                            if let Ok(mut pg) = last_live_pose.lock() {
                                *pg = Some(s.pose);
                            }
                            Some(s)
                        } else {
                            last_scene
                                .lock()
                                .ok()
                                .and_then(|g| g.as_ref().map(|(_, s)| s.clone()))
                        };
                        let pose = scene
                            .as_ref()
                            .map(|s| s.pose)
                            .or_else(|| last_live_pose.lock().ok().and_then(|g| *g));
                        let frame = console_viz::render_nav_map_console(
                            scene.as_ref(),
                            pose,
                            &[],
                            0,
                            0.0,
                            false,
                            &title,
                            &subtitle,
                        );
                        frame.to_console_payload(true, ttl_s, "activity")
                    }
                };
                let url = format!("{base_url}/console");
                let post_fut = client
                    .post(&url)
                    .json(&payload)
                    .timeout(Duration::from_millis(800))
                    .send();
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = post_fut => {}
                }
            }
        });
        *guard = Some(handle);
    }

    fn queue_console_canvas_activity(
        &self,
        frame: &console_viz::ConsoleCanvasFrame,
        show: bool,
        ttl_s: f64,
    ) {
        if !self.console_canvas_ready() {
            return;
        }
        self.ensure_console_activity_worker();
        let payload = frame.to_console_payload(show, ttl_s, "activity");
        if let Ok(mut g) = self.console_activity.slot.latest.lock() {
            *g = Some(ConsoleActivityJob::Frame { payload });
        }
        self.console_activity.slot.notify.notify_one();
    }

    fn queue_console_roam_refresh(&self, title: String, subtitle: String, ttl_s: f64) {
        if !self.console_canvas_ready() {
            return;
        }
        self.ensure_console_activity_worker();
        if let Ok(mut g) = self.console_activity.slot.latest.lock() {
            *g = Some(ConsoleActivityJob::RoamRefresh {
                title,
                subtitle,
                ttl_s,
            });
        }
        self.console_activity.slot.notify.notify_one();
    }

    async fn push_console_canvas_sync(
        &self,
        frame: &console_viz::ConsoleCanvasFrame,
        show: bool,
        ttl_s: f64,
        source: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> bool {
        if !self.console_canvas_ready() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(200) {
            return false;
        }
        let short_deadline = deadline.min(Instant::now() + Duration::from_millis(450));
        let payload = frame.to_console_payload(show, ttl_s, source);
        match self
            .live_post_json("/console", Some(&payload), short_deadline, cancel)
            .await
        {
            Ok(resp) => {
                if let Some(capable) = resp["canvas_capable"].as_bool() {
                    self.console_canvas_supported
                        .store(capable, std::sync::atomic::Ordering::Relaxed);
                }
                resp.get("canvas").is_some_and(Value::is_object)
                    && resp["canvas_capable"] != json!(false)
            }
            Err(_) => false,
        }
    }

    pub(super) async fn push_oled_bitmap(
        &self,
        fb: &[u8; OLED_BYTES],
        deadline: Instant,
        cancel: CancellationToken,
    ) {
        if !matches!(self.target, MouseTarget::Live { .. }) || !self.oled_supported {
            return;
        }
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(fb);
        let short_deadline = deadline.min(Instant::now() + Duration::from_millis(350));
        let payload = json!({
            "bitmap_b64": b64,
            "ttl_s": 30.0,
            "source": "activity",
        });
        let _ = self
            .live_post_json("/oled", Some(&payload), short_deadline, cancel)
            .await;
    }

    async fn tool_set_display(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut oled_body = serde_json::Map::new();
        for key in ["text", "lines", "mood", "show_header", "ttl_s"] {
            if let Some(v) = args.get(key) {
                oled_body.insert(key.into(), v.clone());
            }
        }
        let mut bitmap_meta: Option<Value> = None;
        let mut animation_meta: Option<Value> = None;
        let mut oled_preview_sha: Option<String> = None;
        let mut console_mirror_frame: Option<console_viz::ConsoleCanvasFrame> = None;
        let bitmap_file = args.get("bitmap_file").and_then(Value::as_str);
        let bitmap_files = args.get("bitmap_files").and_then(Value::as_array);
        if bitmap_file.is_some() && bitmap_files.is_some() {
            return Ok(json!({
                "ok": false,
                "error": "set_display cannot combine bitmap_file and bitmap_files",
            }));
        }
        if bitmap_file.is_some() || bitmap_files.is_some() {
            if oled_body.contains_key("text")
                || oled_body.contains_key("lines")
                || oled_body.contains_key("mood")
            {
                return Ok(json!({
                    "ok": false,
                    "error": "set_display bitmap_file/bitmap_files cannot be combined with text, lines, or mood",
                }));
            }
            let invert = args.get("invert").and_then(Value::as_bool).unwrap_or(false);
            let requested_fps = args.get("fps").and_then(Value::as_f64);
            let loop_anim = args.get("loop").and_then(Value::as_bool);
            let Some(scratch) = self.scratchpad.as_ref() else {
                return Ok(json!({
                    "ok": false,
                    "error": "bitmap_file/bitmap_files requires an active session scratchpad",
                }));
            };

            let (frames, delays_ms, meta) = if let Some(rel) = bitmap_file {
                let raw = match scratch
                    .read_work_file_bytes(rel, crate::scratchpad::MAX_PREVIEW_IMAGE_BYTES)
                {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return Ok(json!({
                            "ok": false,
                            "error": format!("failed to read /scratch/{rel}: {err}"),
                        }));
                    }
                };
                let decoded = match encode_oled_frames_from_raw(&raw, rel, invert) {
                    Ok(decoded) => decoded,
                    Err(err) => return Ok(json!({"ok": false, "error": err.to_string()})),
                };
                if self.console_canvas_ready()
                    && let Ok((frame, _, _)) = console_viz::encode_sketch_to_console_canvas(
                        &raw,
                        rel,
                        None,
                        Some("SKETCH"),
                    )
                {
                    console_mirror_frame = Some(frame);
                }
                decoded
            } else {
                let list = bitmap_files.unwrap();
                if list.len() < 2 || list.len() > OLED_MAX_ANIM_FRAMES {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("bitmap_files must contain 2..={OLED_MAX_ANIM_FRAMES} paths"),
                    }));
                }
                let mut frames = Vec::with_capacity(list.len());
                let mut file_names = Vec::with_capacity(list.len());
                for item in list {
                    let Some(rel) = item.as_str() else {
                        return Ok(
                            json!({"ok": false, "error": "bitmap_files entries must be strings"}),
                        );
                    };
                    let raw = match scratch
                        .read_work_file_bytes(rel, crate::scratchpad::MAX_PREVIEW_IMAGE_BYTES)
                    {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            return Ok(json!({
                                "ok": false,
                                "error": format!("failed to read /scratch/{rel}: {err}"),
                            }));
                        }
                    };
                    match encode_oled_framebuffer(&raw, rel, invert) {
                        Ok((fb, _)) => {
                            frames.push(fb);
                            file_names.push(rel.to_owned());
                        }
                        Err(err) => return Ok(json!({"ok": false, "error": err.to_string()})),
                    }
                }
                let delays = vec![OLED_DEFAULT_FRAME_MS; frames.len()];
                let meta = json!({
                    "files": file_names,
                    "format": "frame_list",
                    "width": OLED_W,
                    "height": OLED_H,
                    "frame_count": frames.len(),
                    "inverted": invert,
                });
                (frames, delays, meta)
            };

            use base64::Engine as _;
            if frames.len() == 1 {
                let b64 = base64::engine::general_purpose::STANDARD.encode(frames[0]);
                oled_body.insert("bitmap_b64".into(), json!(b64));
                if let Ok(preview_png) = render_oled_preview_png(&frames[0]) {
                    let sha = sha256_hex(&preview_png);
                    self.save_tool_image(&sha, "png", &preview_png);
                    oled_preview_sha = Some(sha);
                }
                bitmap_meta = Some(meta);
            } else {
                let encoded_rle: Vec<String> = frames
                    .iter()
                    .map(|fb| {
                        base64::engine::general_purpose::STANDARD.encode(encode_packbits_rle(fb))
                    })
                    .collect();
                let rle_wire_bytes: usize = encoded_rle.iter().map(String::len).sum();
                oled_body.insert("frames_rle_b64".into(), json!(encoded_rle));
                let eff_delays: Vec<u64> = if let Some(fps) = requested_fps {
                    oled_body.insert("fps".into(), json!(fps));
                    let ms = (1000.0 / fps).round().clamp(100.0, 2000.0) as u64;
                    vec![ms; frames.len()]
                } else {
                    let all_equal = delays_ms.iter().all(|&d| d == delays_ms[0]);
                    if all_equal {
                        oled_body.insert("frame_ms".into(), json!(delays_ms[0]));
                    } else {
                        oled_body.insert("frame_delays_ms".into(), json!(delays_ms));
                    }
                    delays_ms
                };
                let eff_loop = loop_anim.unwrap_or(true);
                oled_body.insert("loop".into(), json!(eff_loop));
                if let Ok(preview_png) = render_oled_storyboard_png(&frames) {
                    let sha = sha256_hex(&preview_png);
                    self.save_tool_image(&sha, "png", &preview_png);
                    oled_preview_sha = Some(sha);
                }
                let avg_ms = eff_delays.iter().sum::<u64>() / eff_delays.len().max(1) as u64;
                animation_meta = Some(json!({
                    "frame_count": frames.len(),
                    "loop": eff_loop,
                    "avg_frame_ms": avg_ms,
                    "fps": ((1000.0 / avg_ms.max(1) as f64) * 10.0).round() / 10.0,
                    "rle_b64_bytes": rle_wire_bytes,
                }));
                bitmap_meta = Some(meta);
            }
        }
        let has_oled = !oled_body.is_empty();
        if has_oled {
            oled_body.insert("source".into(), json!("llm"));
        }

        let mut led_body = serde_json::Map::new();
        if let Some(v) = args.get("led_chassis").and_then(Value::as_u64) {
            led_body.insert("io4".into(), json!(v.min(255)));
        }
        if let Some(v) = args.get("led_head").and_then(Value::as_u64) {
            led_body.insert("io5".into(), json!(v.min(255)));
        }
        let has_led = !led_body.is_empty();

        if !has_oled && !has_led {
            return Ok(json!({
                "ok": false,
                "error": "set_display requires at least one of text, lines, mood, bitmap_file, bitmap_files, led_chassis, or led_head",
            }));
        }

        match &self.target {
            MouseTarget::Live { .. } => {
                let mut out = json!({"ok": true, "source": "live"});
                if has_oled {
                    match self
                        .live_post_json(
                            "/oled",
                            Some(&Value::Object(oled_body)),
                            deadline,
                            cancel.clone(),
                        )
                        .await
                    {
                        Ok(mut resp) => {
                            if let Some(obj) = resp.as_object_mut() {
                                // Avoid echoing 700+ chars of raw framebuffer base64 back into LLM context.
                                obj.remove("bitmap_b64");
                            }
                            out["oled"] = resp;
                        }
                        Err(err) => {
                            return Ok(json!({
                                "ok": false,
                                "error": format!("OLED update failed: {err}"),
                            }));
                        }
                    }
                }
                if let Some(meta) = bitmap_meta {
                    out["bitmap"] = meta;
                }
                if let Some(anim) = animation_meta {
                    out["animation"] = anim;
                }
                if let Some(sha) = oled_preview_sha {
                    out["oled_preview_sha256"] = json!(sha);
                }
                if has_led {
                    match self
                        .live_post_json(
                            "/led",
                            Some(&Value::Object(led_body)),
                            deadline,
                            cancel.clone(),
                        )
                        .await
                    {
                        Ok(resp) => out["leds"] = resp,
                        Err(err) => {
                            return Ok(json!({
                                "ok": false,
                                "error": format!("LED update failed: {err}"),
                            }));
                        }
                    }
                }
                // Optional console mirroring runs AFTER explicitly requested OLED/LED updates
                // and reports actual daemon acceptance honestly.
                if let Some(frame) = console_mirror_frame {
                    let ttl_s = args
                        .get("ttl_s")
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite() && (0.0..=3600.0).contains(v))
                        .unwrap_or(30.0);
                    let mirrored = self
                        .push_console_canvas_sync(&frame, true, ttl_s, "llm", deadline, cancel)
                        .await;
                    out["console_mirrored"] = json!(mirrored);
                }
                Ok(out)
            }
            MouseTarget::Simulated(_) => {
                let mut out = json!({"ok": true, "source": "simulated"});
                if has_oled {
                    let mut sim_oled = oled_body;
                    if sim_oled.remove("bitmap_b64").is_some()
                        || sim_oled.remove("frames_rle_b64").is_some()
                    {
                        sim_oled.insert("custom_bitmap".into(), json!(true));
                    }
                    out["oled"] = Value::Object(sim_oled);
                }
                if let Some(meta) = bitmap_meta {
                    out["bitmap"] = meta;
                }
                if let Some(anim) = animation_meta {
                    out["animation"] = anim;
                }
                if let Some(sha) = oled_preview_sha {
                    out["oled_preview_sha256"] = json!(sha);
                }
                if has_led {
                    out["leds"] = Value::Object(led_body);
                }
                Ok(out)
            }
        }
    }

    async fn tool_set_console(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut body = serde_json::Map::new();
        let mut has_override = false;
        let mut has_action = false;
        let mut canvas_meta: Option<Value> = None;
        let mut canvas_preview_sha: Option<String> = None;
        let mut sim_canvas_summary: Option<(Value, bool)> = None;

        if let Some(clear) = args.get("clear").and_then(Value::as_bool)
            && clear
        {
            body.insert("clear".into(), json!(true));
            has_action = true;
        }
        let clear_canvas = args.get("clear_canvas").and_then(Value::as_bool) == Some(true);
        if clear_canvas {
            body.insert("clear_canvas".into(), json!(true));
            has_action = true;
        }
        if let Some(mood) = args.get("mood").and_then(Value::as_str) {
            let lower = mood.trim().to_ascii_lowercase();
            if !CONSOLE_VALID_MOODS.contains(&lower.as_str()) {
                return Ok(json!({
                    "ok": false,
                    "error": format!("mood must be one of: {}", CONSOLE_VALID_MOODS.join(", ")),
                }));
            }
            body.insert("mood".into(), json!(lower));
            has_override = true;
            has_action = true;
        }
        if let Some(page) = args.get("page").and_then(Value::as_str) {
            let lower = page.trim().to_ascii_lowercase();
            if !CONSOLE_VALID_PAGES.contains(&lower.as_str()) {
                return Ok(json!({
                    "ok": false,
                    "error": format!("page must be one of: {}", CONSOLE_VALID_PAGES.join(", ")),
                }));
            }
            body.insert("page".into(), json!(lower));
            has_action = true;
        }
        for (field, max_len, is_ov) in [
            ("pill", 19usize, true),
            ("thought", 127usize, true),
            ("speak", 95usize, false),
        ] {
            if let Some(val) = args.get(field) {
                let Some(s) = val.as_str() else {
                    return Ok(json!({"ok": false, "error": format!("{field} must be a string")}));
                };
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.chars().count() > max_len
                    || !trimmed
                        .chars()
                        .all(|c| c.is_ascii() && !c.is_ascii_control())
                {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("{field} must be 1..={max_len} printable ASCII characters"),
                    }));
                }
                let normalized = if field == "pill" {
                    trimmed.to_ascii_uppercase()
                } else {
                    trimmed.to_owned()
                };
                body.insert(field.into(), json!(normalized));
                if is_ov {
                    has_override = true;
                }
                has_action = true;
            }
        }
        if let Some(gaze) = args.get("gaze") {
            let Some(arr) = gaze.as_array().filter(|a| a.len() == 2) else {
                return Ok(json!({"ok": false, "error": "gaze must be [gx, gy] in -100..=100"}));
            };
            let (Some(gx), Some(gy)) = (arr[0].as_i64(), arr[1].as_i64()) else {
                return Ok(json!({"ok": false, "error": "gaze entries must be integers"}));
            };
            if !(-100..=100).contains(&gx) || !(-100..=100).contains(&gy) {
                return Ok(json!({"ok": false, "error": "gaze entries must be in -100..=100"}));
            }
            body.insert("gaze".into(), json!([gx, gy]));
            has_override = true;
            has_action = true;
        }
        if let Some(voice) = args.get("voice").and_then(Value::as_str) {
            let lower = voice.trim().to_ascii_lowercase();
            if !CONSOLE_VALID_VOICES.contains(&lower.as_str()) {
                return Ok(json!({
                    "ok": false,
                    "error": format!("voice must be one of: {}", CONSOLE_VALID_VOICES.join(", ")),
                }));
            }
            body.insert("voice".into(), json!(lower));
            has_action = true;
        }
        if let Some(song) = args.get("song").and_then(Value::as_str) {
            let lower = song.trim().to_ascii_lowercase();
            if !CONSOLE_VALID_SONGS.contains(&lower.as_str()) {
                return Ok(json!({
                    "ok": false,
                    "error": format!("song must be one of: {}", CONSOLE_VALID_SONGS.join(", ")),
                }));
            }
            body.insert("song".into(), json!(lower));
            has_action = true;
        }
        let audio_count = ["voice", "speak", "song"]
            .iter()
            .filter(|k| body.contains_key(**k))
            .count();
        if audio_count > 1 {
            return Ok(json!({
                "ok": false,
                "error": "set_console accepts at most one of voice, speak, or song",
            }));
        }
        if let Some(bl) = args.get("bl").and_then(Value::as_u64) {
            if !(10..=100).contains(&bl) {
                return Ok(json!({"ok": false, "error": "bl must be in 10..=100"}));
            }
            body.insert("bl".into(), json!(bl));
            has_action = true;
        }
        if let Some(vol) = args.get("vol").and_then(Value::as_u64) {
            if vol > 100 {
                return Ok(json!({"ok": false, "error": "vol must be in 0..=100"}));
            }
            body.insert("vol".into(), json!(vol));
            has_action = true;
        }
        let ttl_s_val = if let Some(ttl_s) = args.get("ttl_s").and_then(Value::as_f64) {
            if !ttl_s.is_finite() || !(0.0..=3600.0).contains(&ttl_s) {
                return Ok(json!({"ok": false, "error": "ttl_s must be in 0..=3600"}));
            }
            body.insert("ttl_s".into(), json!(ttl_s));
            Some(ttl_s)
        } else {
            None
        };

        let mut canvas_title: Option<String> = None;
        let mut canvas_subtitle: Option<String> = None;
        for (field, max_len, slot) in [
            (
                "title",
                console_viz::CANVAS_TITLE_MAX_CHARS,
                &mut canvas_title,
            ),
            (
                "subtitle",
                console_viz::CANVAS_SUBTITLE_MAX_CHARS,
                &mut canvas_subtitle,
            ),
        ] {
            if let Some(val) = args.get(field) {
                let Some(s) = val.as_str() else {
                    return Ok(json!({"ok": false, "error": format!("{field} must be a string")}));
                };
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.chars().count() > max_len
                    || !trimmed
                        .chars()
                        .all(|c| c.is_ascii() && !c.is_ascii_control())
                {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("{field} must be 1..={max_len} printable ASCII characters"),
                    }));
                }
                *slot = Some(trimmed.to_owned());
            }
        }
        let image_file = args.get("image_file").and_then(Value::as_str);
        if image_file.is_some() && clear_canvas {
            return Ok(json!({
                "ok": false,
                "error": "set_console cannot combine image_file and clear_canvas=true",
            }));
        }
        if image_file.is_none() && (canvas_title.is_some() || canvas_subtitle.is_some()) {
            return Ok(json!({
                "ok": false,
                "error": "set_console title/subtitle require image_file",
            }));
        }
        if let Some(rel_raw) = image_file {
            let rel = rel_raw.trim();
            if rel.is_empty() || rel.chars().count() > 160 {
                return Ok(json!({
                    "ok": false,
                    "error": "image_file must be 1..=160 characters",
                }));
            }
            if let Err(err) = playtime_protocol::scratchpad::validate_relative_path(rel, false) {
                return Ok(json!({
                    "ok": false,
                    "error": format!("Invalid image_file: {err}"),
                }));
            }
            let Some(scratch) = self.scratchpad.as_ref() else {
                return Ok(json!({
                    "ok": false,
                    "error": "image_file requires an active session scratchpad",
                }));
            };
            let raw = match scratch
                .read_work_file_bytes(rel, crate::scratchpad::MAX_PREVIEW_IMAGE_BYTES)
            {
                Ok(bytes) => bytes,
                Err(err) => {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("failed to read /scratch/{rel}: {err}"),
                    }));
                }
            };
            let (frame, src_w, src_h) = match console_viz::encode_sketch_to_console_canvas(
                &raw,
                rel,
                canvas_title.as_deref(),
                canvas_subtitle.as_deref(),
            ) {
                Ok(encoded) => encoded,
                Err(err) => return Ok(json!({"ok": false, "error": err})),
            };
            let show = body
                .get("page")
                .and_then(Value::as_str)
                .is_none_or(|p| p == "canvas");
            let eff_ttl = ttl_s_val.unwrap_or(60.0);
            if let Ok(preview_png) = frame.render_preview_png() {
                let sha = sha256_hex(&preview_png);
                self.save_tool_image(&sha, "png", &preview_png);
                canvas_preview_sha = Some(sha);
            }
            body.insert("canvas".into(), frame.canvas_object(show, eff_ttl, "llm"));
            canvas_meta = Some(json!({
                "file": rel,
                "src_width": src_w,
                "src_height": src_h,
                "width": console_viz::CANVAS_W,
                "height": console_viz::CANVAS_H,
                "colors": console_viz::CANVAS_PALETTE_COLORS,
                "title": frame.title,
                "subtitle": frame.subtitle,
                "show": show,
            }));
            sim_canvas_summary = Some((
                json!({
                    "id": 1,
                    "title": frame.title,
                    "subtitle": frame.subtitle,
                    "source": "llm",
                    "show": show,
                    "ack_ok": true,
                }),
                show,
            ));
            has_action = true;
        }

        if !has_action {
            return Ok(json!({
                "ok": false,
                "error": "set_console requires at least one of mood, pill, thought, gaze, page, voice, speak, song, bl, vol, image_file, clear=true, or clear_canvas=true",
            }));
        }
        if has_override {
            body.insert("source".into(), json!("llm"));
        }

        match (&self.target, &mut self.sim) {
            (MouseTarget::Live { .. }, _) => {
                match self
                    .live_post_json("/console", Some(&Value::Object(body)), deadline, cancel)
                    .await
                {
                    Ok(resp) => {
                        self.console_supported = true;
                        if let Some(capable) = resp["canvas_capable"].as_bool() {
                            self.console_canvas_supported
                                .store(capable, std::sync::atomic::Ordering::Relaxed);
                        }
                        let mut out = json!({
                            "ok": true,
                            "source": "live",
                            "connected": resp["connected"],
                            "session_ready": resp["session_ready"],
                            "canvas_capable": resp["canvas_capable"],
                            "page": resp["page"],
                            "backlight_pct": resp["backlight_pct"],
                        });
                        if let Some(ov) = resp.get("override").filter(|v| !v.is_null()) {
                            out["override"] = ov.clone();
                        }
                        if let Some(cv) = resp.get("canvas").filter(|v| !v.is_null()) {
                            out["canvas"] = cv.clone();
                        }
                        if let Some(meta) = canvas_meta {
                            out["sketch"] = meta;
                        }
                        if let Some(sha) = canvas_preview_sha {
                            out["canvas_preview_sha256"] = json!(sha);
                        }
                        if resp["cleared"] == true {
                            out["cleared"] = json!(true);
                        }
                        if resp["canvas_cleared"] == true {
                            out["canvas_cleared"] = json!(true);
                        }
                        Ok(out)
                    }
                    Err(err) => Ok(json!({
                        "ok": false,
                        "error": format!("console update failed: {err}"),
                    })),
                }
            }
            (MouseTarget::Simulated(_), Some(sim)) => {
                let now = Instant::now();
                sim.expire_console(now);
                if body.get("clear") == Some(&json!(true)) {
                    sim.console_override = None;
                    sim.console_override_expires_at = None;
                    sim.console_canvas = None;
                    sim.console_canvas_expires_at = None;
                    if sim.console_page == "canvas" {
                        sim.console_page = "face".into();
                    }
                }
                if clear_canvas {
                    sim.console_canvas = None;
                    sim.console_canvas_expires_at = None;
                    if sim.console_page == "canvas" {
                        sim.console_page = "face".into();
                    }
                }
                if let Some(p) = body.get("page").and_then(Value::as_str) {
                    sim.apply_console_page(p);
                }
                if let Some(bl) = body.get("bl").and_then(Value::as_u64) {
                    sim.console_bl = bl as u8;
                }
                if let Some(vol) = body.get("vol").and_then(Value::as_u64) {
                    sim.console_vol = vol as u8;
                }
                if has_override {
                    let ttl_s = ttl_s_val.unwrap_or(30.0);
                    sim.console_override_expires_at =
                        (ttl_s > 0.0).then(|| now + Duration::from_secs_f64(ttl_s));
                    let mut ov = sim
                        .console_override
                        .as_ref()
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    for (dst, src) in [
                        ("mood", "mood"),
                        ("pill", "pill"),
                        ("txt", "thought"),
                        ("gaze", "gaze"),
                    ] {
                        if let Some(v) = body.get(src) {
                            ov.insert(dst.into(), v.clone());
                        }
                    }
                    ov.insert("source".into(), json!("llm"));
                    sim.console_override = Some(Value::Object(ov));
                }
                if let Some((mut cv_summary, show)) = sim_canvas_summary {
                    let id = sim.console_next_canvas_id;
                    sim.console_next_canvas_id = sim.console_next_canvas_id.wrapping_add(1).max(1);
                    if let Some(obj) = cv_summary.as_object_mut() {
                        obj.insert("id".into(), json!(id));
                    }
                    let ttl_s = ttl_s_val.unwrap_or(60.0);
                    sim.console_canvas_expires_at =
                        (ttl_s > 0.0).then(|| now + Duration::from_secs_f64(ttl_s));
                    sim.console_canvas = Some(cv_summary);
                    if show {
                        sim.console_page = "canvas".into();
                    }
                }
                let (eff_page, ov_view, cv_view) = sim.effective_console_view(now);
                let mut out = json!({
                    "ok": true,
                    "source": "simulated",
                    "connected": true,
                    "session_ready": true,
                    "canvas_capable": true,
                    "page": eff_page,
                    "backlight_pct": sim.console_bl,
                });
                if let Some(ov_json) = ov_view {
                    out["override"] = ov_json;
                }
                if let Some(cv_json) = cv_view {
                    out["canvas"] = cv_json;
                }
                if let Some(meta) = canvas_meta {
                    out["sketch"] = meta;
                }
                if let Some(sha) = canvas_preview_sha {
                    out["canvas_preview_sha256"] = json!(sha);
                }
                if body.get("clear") == Some(&json!(true)) {
                    out["cleared"] = json!(true);
                }
                if clear_canvas {
                    out["canvas_cleared"] = json!(true);
                }
                Ok(out)
            }
            _ => Err("inconsistent mouse workspace state".into()),
        }
    }

    async fn tool_reset_map(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        // B1: Always preserve landmarks from the LLM tool (dropping keep-outs stays operator-only)
        // and refuse to mutate map state while disarmed or while any controller is moving Mouse.
        if args
            .get("keep_landmarks")
            .and_then(Value::as_bool)
            .is_some_and(|keep| !keep)
        {
            return Ok(json!({
                "ok": false,
                "vetoed": true,
                "reason": "landmarks_protected",
                "error": "reset_map always preserves landmarks so keep-outs cannot be erased",
            }));
        }
        if self.motion_dispatched {
            return Ok(spatial::veto("previous_motion_unconfirmed"));
        }
        if !self.allow_motion {
            return Ok(spatial::veto("motion_disabled"));
        }
        match (&self.target, &mut self.sim) {
            (MouseTarget::Live { .. }, _) => {
                // B1: Verify live supervisor is idle (not moving or roaming under another
                // controller) BEFORE issuing POST /map/reset?keep_landmarks=1.
                let pre_vitals = self.fetch_vitals(deadline, cancel.clone()).await?;
                if pre_vitals["motion_mode"] != "idle"
                    || pre_vitals["roam_active"] == true
                    || pre_vitals["moving_now"] == true
                {
                    return Ok(json!({
                        "ok": false,
                        "vetoed": true,
                        "reason": "motion_busy",
                        "note": "Cannot reset map while Mouse is moving or roaming.",
                    }));
                }
                let prior_epoch = pre_vitals
                    .pointer("/world/map_epoch")
                    .and_then(Value::as_u64);
                let resp = self
                    .live_post_json(
                        "/map/reset?keep_landmarks=1",
                        Some(&json!({})),
                        deadline,
                        cancel,
                    )
                    .await?;
                // N1: Require explicit ok=true from moused rather than manufacturing success.
                if resp.get("ok").and_then(Value::as_bool) != Some(true) {
                    let err = resp
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("daemon did not confirm map reset");
                    return Ok(json!({
                        "ok": false,
                        "source": "live",
                        "error": err,
                    }));
                }
                self.offered = None;
                if let Ok(mut guard) = self.last_scene.lock() {
                    *guard = None;
                }
                if let Ok(mut guard) = self.last_live_pose.lock() {
                    *guard = None;
                }
                self.views.advance_map_epoch();
                self.views.save_for_notes(&self.notes_path);
                if let Some(ep) = prior_epoch {
                    self.last_live_map_epoch = Some(ep.saturating_add(1));
                }
                let mut out = json!({
                    "ok": true,
                    "source": "live",
                    "keep_landmarks": true,
                });
                if let Some(rev) = resp.get("revision").filter(|v| !v.is_null()) {
                    out["revision"] = rev.clone();
                }
                if let Some(ep) = resp.get("map_epoch").filter(|v| !v.is_null()) {
                    out["map_epoch"] = ep.clone();
                }
                if let Some(unc) = resp.get("pose_uncertain").and_then(Value::as_bool) {
                    out["pose_uncertain"] = json!(unc);
                } else {
                    out["pose_uncertain"] = Value::Null;
                }
                Ok(out)
            }
            (MouseTarget::Simulated(_), Some(sim)) => {
                // B3: Keep the simulated rover at its true physical pose relative to room walls
                // and retained keep-out pins, clear occupancy cells completely before rescanning,
                // reset the trail to the current physical position, and advance the visual epoch.
                self.offered = None;
                if let Ok(mut guard) = self.last_scene.lock() {
                    *guard = None;
                }
                sim.cells.fill(landmarks::UNKNOWN);
                sim.trail = vec![sim.pose.position];
                sim.frames.clear();
                sim.inspection = Default::default();
                sim.pose_uncertain = false;
                sim.revision = sim.revision.saturating_add(1);
                sim.scan();
                self.views.advance_map_epoch();
                self.views.save_for_notes(&self.notes_path);
                Ok(json!({
                    "ok": true,
                    "source": "simulated",
                    "keep_landmarks": true,
                    "revision": sim.revision,
                    "pose": sim.pose,
                    "pose_uncertain": false,
                }))
            }
            _ => Err("inconsistent mouse workspace state".into()),
        }
    }

    async fn tool_stop(&mut self, deadline: Instant, cancel: CancellationToken) -> Result<Value> {
        match &self.target {
            MouseTarget::Live { .. } => {
                let resp = self.live_post_json("/stop", None, deadline, cancel).await?;
                self.motion_dispatched = false;
                Ok(json!({"ok": true, "response": resp}))
            }
            MouseTarget::Simulated(_) => {
                Ok(json!({"ok": true, "source": "simulated", "stopped": true}))
            }
        }
    }

    fn tool_power_off(&self, args: &Value) -> Value {
        if matches!(self.target, MouseTarget::Simulated(_)) {
            return json!({
                "ok": false,
                "reason": "simulated_rover",
                "error": "Host power_off is only available on a live Mouse rover.",
            });
        }
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(|s| {
                s.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(120)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "operator_request".to_owned());
        json!({
            "ok": true,
            "pending_confirmation": true,
            "action": "power_off",
            "reason": reason,
            "note": "Queued a Confirm & Power Off card for the operator. Do not claim Mouse is powered off until the operator clicks Confirm & Power Off.",
        })
    }

    pub async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        let mut residuals = Vec::new();
        if matches!(self.target, MouseTarget::Live { .. }) && self.motion_dispatched {
            let stop_deadline = deadline.min(Instant::now() + Duration::from_secs(3));
            if let Err(error) = self
                .live_post_json("/stop", None, stop_deadline, CancellationToken::new())
                .await
            {
                residuals.push(format!("mouse emergency stop failed: {error}"));
            } else {
                self.motion_dispatched = false;
            }
        }
        let pending = std::mem::take(&mut self.lingering_arena_helpers);
        for (pgid, priv_dir) in pending {
            #[cfg(unix)]
            let still_alive = if let Some(raw) = pgid {
                use rustix::process::{Pid, Signal, kill_process_group};
                let wait_until = deadline.min(Instant::now() + Duration::from_millis(500));
                while arena_pgid_alive(raw) && Instant::now() < wait_until {
                    if let Some(p) = Pid::from_raw(raw) {
                        let _ = kill_process_group(p, Signal::KILL);
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                arena_pgid_alive(raw)
            } else {
                false
            };
            #[cfg(not(unix))]
            let still_alive = false;
            if still_alive {
                residuals.push(format!(
                    "arena camera helper process group {:?} still alive; keeping {}",
                    pgid,
                    priv_dir.display()
                ));
                self.lingering_arena_helpers.push((pgid, priv_dir));
            } else {
                let _ = fs::remove_dir_all(&priv_dir);
            }
        }
        residuals
    }
}

pub struct MouseEffects<M> {
    pub inner: M,
    pub workspace: Arc<Mutex<MouseWorkspace>>,
}

#[async_trait::async_trait]
impl<M: Effects> Effects for MouseEffects<M> {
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
                    Err(error) => Outcome::Failed(format!("mouse rover unreachable: {error}")),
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

fn is_standby_status(status: &Value) -> bool {
    status["standby"]["mode"].as_str() == Some("standby")
        || status["standby"]["usb_vbus_off"].as_bool() == Some(true)
}

fn gimbal_pose(resp: &Value) -> Result<(f64, f64)> {
    let g = resp.get("gimbal").unwrap_or(resp);
    Ok((
        g["pan_deg"].as_f64().ok_or("missing gimbal pan")?,
        g["tilt_deg"].as_f64().ok_or("missing gimbal tilt")?,
    ))
}

fn settle_ms(old: (f64, f64), new: (f64, f64), estimate: Option<u64>) -> u64 {
    let delta = (new.0 - old.0).abs() + (new.1 - old.1).abs();
    estimate.filter(|x| *x > 0).unwrap_or_else(|| {
        if delta < 1. {
            150
        } else {
            (720. + 6.5 * delta).ceil() as u64
        }
    })
}

async fn bounded<T>(
    deadline: Instant,
    cancel: &CancellationToken,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("mouse tool cancelled".into()),
        _ = tokio::time::sleep_until(deadline) => Err("mouse tool deadline expired".into()),
        result = future => result,
    }
}

fn normalize_rover_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = reqwest::Url::parse(&with_scheme)?;
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("mouse URL must be a plain http://host:port address".into());
    }
    Ok(with_scheme)
}

/// Build the HTTP/1.1 client for `moused`.
///
/// `moused` replies with `Connection: close`, so disable idle keep-alive pooling and
/// resolve DNS hostnames (such as `.local` mDNS names) once up front preferring IPv4
/// so per-request `AF_UNSPEC` / IPv6 `AAAA` lookups cannot intermittently stall `GET /motion` polls.
fn build_rover_http_client(normalized_url: &str) -> Result<reqwest::Client> {
    use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .http1_only()
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_millis(2500));
    if let Ok(parsed) = reqwest::Url::parse(normalized_url)
        && let Some(host) = parsed.host_str()
        && host.parse::<IpAddr>().is_err()
        && let Some(port) = parsed.port_or_known_default()
        && let Ok(addrs) = (host, port).to_socket_addrs()
    {
        let mut chosen: Option<SocketAddr> = None;
        for addr in addrs {
            if addr.is_ipv4() {
                chosen = Some(addr);
                break;
            }
            if chosen.is_none() {
                chosen = Some(addr);
            }
        }
        if let Some(addr) = chosen {
            builder = builder.resolve(host, addr);
        }
    }
    Ok(builder.build()?)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

const OLED_W: u32 = 128;
const OLED_H: u32 = 32;
const OLED_BYTES: usize = 512;
const OLED_MAX_ANIM_FRAMES: usize = 32;
const OLED_MIN_FRAME_MS: u64 = 100;
const OLED_MAX_FRAME_MS: u64 = 2_000;
const OLED_DEFAULT_FRAME_MS: u64 = 200;

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// PackBits RLE encoder matching `moused`'s `T=31` / `frames_rle_b64` decoder.
fn encode_packbits_rle(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut i = 0;
    while i < data.len() {
        let mut run = 1;
        while i + run < data.len() && run < 128 && data[i + run] == data[i] {
            run += 1;
        }
        if run >= 3 {
            out.push((257 - run) as u8);
            out.push(data[i]);
            i += run;
        } else {
            let start = i;
            let mut lit = 0;
            while i < data.len() && lit < 128 {
                let mut ahead = 1;
                while i + ahead < data.len() && ahead < 3 && data[i + ahead] == data[i] {
                    ahead += 1;
                }
                if ahead >= 3 {
                    break;
                }
                i += 1;
                lit += 1;
            }
            out.push((lit - 1) as u8);
            out.extend_from_slice(&data[start..start + lit]);
        }
    }
    out
}

fn image_to_oled_framebuffer(
    img: image::DynamicImage,
    invert: bool,
) -> ([u8; OLED_BYTES], u32, u32, u32, bool) {
    let orig_w = img.width();
    let orig_h = img.height();
    let resized = orig_w != OLED_W || orig_h != OLED_H;
    let fitted = if resized {
        let filter = if orig_w.is_multiple_of(OLED_W) && orig_h.is_multiple_of(OLED_H) {
            image::imageops::FilterType::Nearest
        } else {
            image::imageops::FilterType::Triangle
        };
        img.resize_exact(OLED_W, OLED_H, filter)
    } else {
        img
    };
    let gray = fitted.to_luma8();
    let mut fb = [0u8; OLED_BYTES];
    let mut lit_pixels = 0u32;
    for y in 0..OLED_H {
        for x in 0..OLED_W {
            let on = (gray.get_pixel(x, y)[0] >= 128) ^ invert;
            if on {
                fb[((y >> 3) * OLED_W + x) as usize] |= 1u8 << (y & 7);
                lit_pixels += 1;
            }
        }
    }
    (fb, orig_w, orig_h, lit_pixels, resized)
}

/// Decode a `/scratch` file into 1..=32 OLED framebuffers + per-frame delays.
/// Automatically expands multi-frame animated GIFs while preserving static PNG/JPEG/raw .bin.
fn encode_oled_frames_from_raw(
    raw: &[u8],
    rel: &str,
    invert: bool,
) -> Result<(Vec<[u8; OLED_BYTES]>, Vec<u64>, Value)> {
    if matches!(image::guess_format(raw), Ok(image::ImageFormat::Gif)) {
        use image::AnimationDecoder as _;
        let decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(raw))
            .map_err(|e| format!("invalid GIF {rel}: {e}"))?;
        let mut frames = Vec::new();
        let mut delays_ms = Vec::new();
        let mut source_size = (OLED_W, OLED_H);
        let mut any_resized = false;
        for frame_res in decoder.into_frames() {
            let frame = frame_res.map_err(|e| format!("invalid GIF frame in {rel}: {e}"))?;
            if frames.len() >= OLED_MAX_ANIM_FRAMES {
                return Err(format!(
                    "{rel} exceeds {OLED_MAX_ANIM_FRAMES} frames; keep OLED animations <= {OLED_MAX_ANIM_FRAMES} frames"
                )
                .into());
            }
            let (numer, denom) = frame.delay().numer_denom_ms();
            let raw_ms = if denom == 0 {
                0
            } else {
                u64::from(numer) / u64::from(denom)
            };
            let delay = if raw_ms == 0 {
                OLED_DEFAULT_FRAME_MS
            } else {
                raw_ms.clamp(OLED_MIN_FRAME_MS, OLED_MAX_FRAME_MS)
            };
            let (fb, w, h, _, resized) = image_to_oled_framebuffer(
                image::DynamicImage::ImageRgba8(frame.into_buffer()),
                invert,
            );
            source_size = (w, h);
            any_resized |= resized;
            frames.push(fb);
            delays_ms.push(delay);
        }
        if frames.is_empty() {
            return Err(format!("{rel} contains no GIF frames").into());
        }
        let mut meta = json!({
            "file": rel,
            "format": if frames.len() > 1 { "gif_animation" } else { "image" },
            "source_width": source_size.0,
            "source_height": source_size.1,
            "width": OLED_W,
            "height": OLED_H,
            "frame_count": frames.len(),
            "inverted": invert,
        });
        if any_resized {
            meta["resized"] = json!(true);
        }
        return Ok((frames, delays_ms, meta));
    }
    let (fb, meta) = encode_oled_framebuffer(raw, rel, invert)?;
    Ok((vec![fb], vec![OLED_DEFAULT_FRAME_MS], meta))
}

/// Convert a `/scratch` image (PNG/JPEG/BMP/GIF) or raw 512-byte SSD1306
/// page-major framebuffer into the 512-byte framebuffer expected by `moused /oled`.
fn encode_oled_framebuffer(
    raw: &[u8],
    rel: &str,
    invert: bool,
) -> Result<([u8; OLED_BYTES], Value)> {
    if let Ok(img) = image::load_from_memory(raw) {
        let (fb, orig_w, orig_h, lit_pixels, resized) = image_to_oled_framebuffer(img, invert);
        let mut meta = json!({
            "file": rel,
            "format": "image",
            "source_width": orig_w,
            "source_height": orig_h,
            "width": OLED_W,
            "height": OLED_H,
            "lit_pixels": lit_pixels,
            "inverted": invert,
        });
        if resized {
            meta["resized"] = json!(true);
        }
        return Ok((fb, meta));
    }
    if raw.len() == OLED_BYTES {
        let mut fb = [0u8; OLED_BYTES];
        let mut lit_pixels = 0u32;
        for (dst, &src) in fb.iter_mut().zip(raw.iter()) {
            let b = if invert { !src } else { src };
            *dst = b;
            lit_pixels += b.count_ones();
        }
        return Ok((
            fb,
            json!({
                "file": rel,
                "format": "raw_ssd1306",
                "width": OLED_W,
                "height": OLED_H,
                "lit_pixels": lit_pixels,
                "inverted": invert,
            }),
        ));
    }
    Err(format!(
        "{rel} must be a PNG/JPEG/BMP/GIF image or a raw 512-byte SSD1306 framebuffer ({} B)",
        raw.len()
    )
    .into())
}

fn blit_oled_fb(img: &mut image::RgbImage, fb: &[u8; OLED_BYTES], ox: u32, oy: u32, scale: u32) {
    let border = image::Rgb([32, 46, 68]);
    let w_px = OLED_W * scale;
    let h_px = OLED_H * scale;
    for x in (ox.saturating_sub(1))..=(ox + w_px) {
        if x < img.width() {
            if oy > 0 {
                img.put_pixel(x, oy - 1, border);
            }
            if oy + h_px < img.height() {
                img.put_pixel(x, oy + h_px, border);
            }
        }
    }
    for y in (oy.saturating_sub(1))..=(oy + h_px) {
        if y < img.height() {
            if ox > 0 {
                img.put_pixel(ox - 1, y, border);
            }
            if ox + w_px < img.width() {
                img.put_pixel(ox + w_px, y, border);
            }
        }
    }
    let lit = image::Rgb([232, 244, 255]);
    let off = image::Rgb([12, 19, 32]);
    for y in 0..OLED_H {
        for x in 0..OLED_W {
            let on = (fb[((y >> 3) * OLED_W + x) as usize] >> (y & 7)) & 1 != 0;
            let px = if on { lit } else { off };
            let bx = ox + x * scale;
            let by = oy + y * scale;
            for dy in 0..scale {
                for dx in 0..scale {
                    img.put_pixel(bx + dx, by + dy, px);
                }
            }
        }
    }
}

/// Render a crisp 4x upscaled preview PNG (520x136 with dark bezel) of a
/// 128x32 SSD1306 framebuffer for inline chat display.
fn render_oled_preview_png(fb: &[u8; OLED_BYTES]) -> Result<Vec<u8>> {
    const SCALE: u32 = 4;
    const PAD: u32 = 4;
    let out_w = OLED_W * SCALE + PAD * 2;
    let out_h = OLED_H * SCALE + PAD * 2;
    let mut img = image::RgbImage::from_pixel(out_w, out_h, image::Rgb([7, 11, 18]));
    blit_oled_fb(&mut img, fb, PAD, PAD, SCALE);
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    Ok(png)
}

/// Render a compact 2-column OLED storyboard contact sheet (up to 8 sampled frames
/// at 2x pixel scale) for inline chat display of custom animations.
fn render_oled_storyboard_png(frames: &[[u8; OLED_BYTES]]) -> Result<Vec<u8>> {
    const SCALE: u32 = 2;
    const PAD: u32 = 6;
    const GAP: u32 = 8;
    const MAX_TILES: usize = 8;
    let count = frames.len().min(MAX_TILES);
    let cols = if count <= 1 { 1 } else { 2 };
    let rows = count.div_ceil(cols);
    let tile_w = OLED_W * SCALE;
    let tile_h = OLED_H * SCALE;
    let out_w = PAD * 2 + (cols as u32) * tile_w + ((cols - 1) as u32) * GAP;
    let out_h = PAD * 2 + (rows as u32) * tile_h + ((rows - 1) as u32) * GAP;
    let mut img = image::RgbImage::from_pixel(out_w, out_h, image::Rgb([7, 11, 18]));
    for i in 0..count {
        let src_idx = if frames.len() <= MAX_TILES {
            i
        } else {
            (i * (frames.len() - 1)) / (MAX_TILES - 1)
        };
        let c = (i % cols) as u32;
        let r = (i / cols) as u32;
        let ox = PAD + c * (tile_w + GAP);
        let oy = PAD + r * (tile_h + GAP);
        blit_oled_fb(&mut img, &frames[src_idx], ox, oy, SCALE);
    }
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    Ok(png)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn compact_hardware_identity(status: &Value, mount: CameraMount) -> Option<Value> {
    let hw = status.get("hardware").filter(|v| v.is_object());
    let has_mouse_schema = hw
        .and_then(|h| h["schema"].as_str())
        .is_some_and(|s| s.starts_with("mouse.hardware"));
    let has_rig =
        status["sensor_rig"].is_string() || hw.and_then(|h| h["sensor_rig"].as_str()).is_some();
    if !has_mouse_schema && !has_rig {
        return None;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("name".into(), json!("Mouse"));
    obj.insert("platform".into(), json!("Waveshare RaspRover 4WD"));
    if status["host"]["pmic_power"].is_object() {
        obj.insert("sbc".into(), json!("Raspberry Pi 5"));
    }
    if let Some(rig) = hw
        .and_then(|h| h["sensor_rig"].as_str())
        .or_else(|| status["sensor_rig"].as_str())
    {
        obj.insert("sensor_rig".into(), json!(rig));
    }
    obj.insert("camera_mount".into(), json!(mount));
    if let Some(hw) = hw {
        if let Some(src) = hw["camera"]["source"].as_str() {
            obj.insert("camera_source".into(), json!(src));
        }
        if let Some(wheels) = hw.get("encoder_wheels").filter(|v| v.is_array()) {
            obj.insert("encoder_wheels".into(), wheels.clone());
        }
        if let Some(h_mm) = hw["lidar"]["height_mm"].as_f64() {
            obj.insert(
                "lidar".into(),
                json!({"model": "Waveshare D500/LD19 2D LiDAR", "height_mm": h_mm}),
            );
        }
        if let Some(mic) = hw["microphone"].as_str() {
            obj.insert("microphone".into(), json!(mic));
        }
        if hw["front_depth"]["enabled"] == true {
            obj.insert("front_depth".into(), json!("DFRobot VL53L7CX 8x8 ToF"));
        }
        if hw["rear_depth"]["enabled"] == true {
            obj.insert("rear_depth".into(), json!("DFRobot VL53L7CX 8x8 ToF"));
        }
    }
    if status["console"]["enabled"] == true {
        obj.insert(
            "console".into(),
            json!("Waveshare RP2040 1.69\" Touch LCD + IMU"),
        );
    }
    if let Some(fw) = status["esp32"]["fw"].as_u64() {
        obj.insert("esp32_base_fw".into(), json!(fw));
    }
    Some(Value::Object(obj))
}

fn compact_host_telemetry(status: &Value) -> Option<Value> {
    let host = status.get("host").and_then(Value::as_object)?;
    let mut obj = serde_json::Map::new();
    if let Some(up) = status["uptime_s"].as_f64() {
        obj.insert("uptime_s".into(), json!(round1(up)));
    }
    if let Some(r) = host.get("cpu_usage_ratio").and_then(Value::as_f64) {
        obj.insert("cpu_usage_pct".into(), json!(round1(r * 100.0)));
    }
    if let Some(t) = host.get("cpu_temp_c").and_then(Value::as_f64) {
        obj.insert("cpu_temp_c".into(), json!(round1(t)));
    }
    if let Some(f) = host.get("cpu_freq_mhz").and_then(Value::as_f64) {
        obj.insert("cpu_freq_mhz".into(), json!(round1(f)));
    }
    if let Some(g) = host.get("cpu_governor").and_then(Value::as_str) {
        obj.insert("cpu_governor".into(), json!(g));
    }
    if let Some(c) = host.get("cpu_cores").and_then(Value::as_u64) {
        obj.insert("cpu_cores".into(), json!(c));
    }
    if let (Some(l1), Some(l5), Some(l15)) = (
        host.get("load1").and_then(Value::as_f64),
        host.get("load5").and_then(Value::as_f64),
        host.get("load15").and_then(Value::as_f64),
    ) {
        obj.insert(
            "load_avg".into(),
            json!([round2(l1), round2(l5), round2(l15)]),
        );
    }
    if let (Some(used), Some(total)) = (
        host.get("mem_used_bytes").and_then(Value::as_u64),
        host.get("mem_total_bytes").and_then(Value::as_u64),
    ) {
        let mib = 1024.0 * 1024.0;
        obj.insert("ram_used_mib".into(), json!(round1(used as f64 / mib)));
        obj.insert("ram_total_mib".into(), json!(round1(total as f64 / mib)));
        if let Some(r) = host.get("mem_used_ratio").and_then(Value::as_f64) {
            obj.insert("ram_used_pct".into(), json!(round1(r * 100.0)));
        }
    }
    if let Some(disk) = host.get("disk").and_then(Value::as_object) {
        let gib = 1024.0 * 1024.0 * 1024.0;
        let mut d = serde_json::Map::new();
        if let Some(u) = disk.get("used_bytes").and_then(Value::as_u64) {
            d.insert("used_gib".into(), json!(round2(u as f64 / gib)));
        }
        if let Some(a) = disk.get("available_bytes").and_then(Value::as_u64) {
            d.insert("avail_gib".into(), json!(round2(a as f64 / gib)));
        }
        if let Some(t) = disk.get("total_bytes").and_then(Value::as_u64) {
            d.insert("total_gib".into(), json!(round2(t as f64 / gib)));
        }
        if let Some(r) = disk.get("used_ratio").and_then(Value::as_f64) {
            d.insert("used_pct".into(), json!(round1(r * 100.0)));
        }
        if !d.is_empty() {
            obj.insert("disk".into(), Value::Object(d));
        }
    }
    if let Some(fan) = host.get("fan").and_then(Value::as_object) {
        let mut f = serde_json::Map::new();
        if let Some(rpm) = fan.get("rpm").and_then(Value::as_u64) {
            f.insert("rpm".into(), json!(rpm));
        }
        if let Some(r) = fan.get("pwm_ratio").and_then(Value::as_f64) {
            f.insert("pwm_pct".into(), json!(round1(r * 100.0)));
        }
        if !f.is_empty() {
            obj.insert("fan".into(), Value::Object(f));
        }
    }
    if let Some(pmic) = host.get("pmic_power").and_then(Value::as_object) {
        let mut p = serde_json::Map::new();
        for (dst, src) in [
            ("total_w", "total_watts"),
            ("ext5v_v", "ext5v_volts"),
            ("vdd_core_w", "vdd_core_watts"),
            ("wifi_w", "wifi_watts"),
        ] {
            if let Some(v) = pmic.get(src).and_then(Value::as_f64) {
                p.insert(dst.into(), json!(round2(v)));
            }
        }
        if !p.is_empty() {
            obj.insert("pmic".into(), Value::Object(p));
        }
    }
    let wifi_entry = host
        .get("wifi")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object);
    let wifi_iface = wifi_entry
        .and_then(|w| w.get("iface"))
        .and_then(Value::as_str);
    let net_entry = host.get("net").and_then(Value::as_array).and_then(|arr| {
        arr.iter().find_map(|item| {
            let m = item.as_object()?;
            let iface = m.get("iface")?.as_str()?;
            if wifi_iface.is_some_and(|w| w == iface)
                || (wifi_iface.is_none() && m.get("carrier") == Some(&Value::Bool(true)))
            {
                Some(m)
            } else {
                None
            }
        })
    });
    if wifi_entry.is_some() || net_entry.is_some() {
        let mut w = serde_json::Map::new();
        if let Some(iface) = wifi_iface.or_else(|| net_entry.and_then(|n| n.get("iface")?.as_str()))
        {
            w.insert("iface".into(), json!(iface));
        }
        if let Some(we) = wifi_entry {
            if let Some(s) = we.get("signal_dbm").and_then(Value::as_f64) {
                w.insert("signal_dbm".into(), json!(round1(s)));
            }
            if let Some(q) = we.get("link_quality").and_then(Value::as_f64) {
                w.insert("link_quality".into(), json!(round1(q)));
            }
            if let Some(r) = we.get("retries").and_then(Value::as_u64) {
                w.insert("retries".into(), json!(r));
            }
        }
        if let Some(ne) = net_entry {
            let mib = 1024.0 * 1024.0;
            if let Some(rx) = ne.get("rx_bytes").and_then(Value::as_u64) {
                w.insert("rx_mib".into(), json!(round2(rx as f64 / mib)));
            }
            if let Some(tx) = ne.get("tx_bytes").and_then(Value::as_u64) {
                w.insert("tx_mib".into(), json!(round2(tx as f64 / mib)));
            }
            if let Some(e) = ne.get("rx_errors").and_then(Value::as_u64) {
                w.insert("rx_errors".into(), json!(e));
            }
            if let Some(e) = ne.get("tx_errors").and_then(Value::as_u64) {
                w.insert("tx_errors".into(), json!(e));
            }
        }
        if !w.is_empty() {
            obj.insert("wifi".into(), Value::Object(w));
        }
    }
    (!obj.is_empty()).then_some(Value::Object(obj))
}

const CONSOLE_VALID_MOODS: &[&str] = &[
    "ready",
    "happy",
    "thinking",
    "exploring",
    "alert",
    "drop",
    "charging",
    "low_batt",
    "sleepy",
    "petted",
    "surprised",
];
const CONSOLE_VALID_PAGES: &[&str] = &["face", "radar", "controls", "thought", "imu", "canvas"];
const CONSOLE_VALID_VOICES: &[&str] = &[
    "squeak", "happy", "curious", "thinking", "whoa", "alert", "uh_oh", "sleepy", "charging",
    "boot", "error", "tick",
];
const CONSOLE_VALID_SONGS: &[&str] = &["arp", "poly", "mod", "stop"];
const MAX_COMPACT_CONSOLE_EVENTS: usize = 6;
const MAX_COMPACT_TACTILE_OBSTACLES: usize = 12;

fn compact_console_surface(v: Option<&Value>) -> Option<Value> {
    let s = v?.as_object()?;
    let surface = s.get("surface")?.as_str()?.trim();
    if surface.is_empty() {
        return None;
    }
    let mut out = serde_json::Map::new();
    out.insert("surface".into(), json!(surface));
    if let Some(rms) = s.get("vib_rms_mg").and_then(Value::as_u64) {
        out.insert("vib_rms_mg".into(), json!(rms));
    }
    if let Some(ema) = s
        .get("vib_ema_mg")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && *x >= 0.0)
    {
        out.insert("vib_ema_mg".into(), json!(round1(ema)));
    }
    if let Some(active) = s.get("rough_active").and_then(Value::as_bool) {
        out.insert("rough_active".into(), json!(active));
    }
    if let Some(trans) = s.get("rough_transitions").and_then(Value::as_u64) {
        out.insert("rough_transitions".into(), json!(trans));
    }
    if let Some(age) = s.get("age_ms").and_then(Value::as_u64) {
        out.insert("age_ms".into(), json!(age));
    }
    Some(Value::Object(out))
}

fn compact_console_event(ev: &Value) -> Option<Value> {
    let obj = ev.as_object()?;
    let kind = obj.get("kind")?.as_str()?;
    let mut out = serde_json::Map::new();
    if let Some(seq) = obj.get("seq").and_then(Value::as_u64) {
        out.insert("seq".into(), json!(seq));
    }
    out.insert("kind".into(), json!(kind));
    if let Some(detail) = obj.get("detail").and_then(Value::as_object) {
        for key in [
            "act",
            "accepted",
            "dir",
            "mg",
            "reflex_triggered",
            "obstacle_marked",
            "lift_event_id",
            "was_moving",
            "lift_latched",
            "page",
        ] {
            if let Some(v) = detail.get(key).filter(|v| !v.is_null()) {
                out.insert(key.into(), v.clone());
            }
        }
    }
    Some(Value::Object(out))
}

fn compact_console_telemetry(status: &Value) -> Option<Value> {
    let c = status.get("console").and_then(Value::as_object)?;
    let mut obj = serde_json::Map::new();
    for key in [
        "connected",
        "session_ready",
        "canvas_capable",
        "page",
        "backlight_pct",
        "imu_ok",
        "lift_latched",
        "lift_hold_active",
        "lift_event_id",
        "lift_count",
        "bump_count",
        "bump_reflex_count",
    ] {
        if let Some(v) = c.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.into(), v.clone());
        }
    }
    let surface_src = c
        .get("surface")
        .filter(|v| v.is_object())
        .or_else(|| status.pointer("/motion/surface").filter(|v| v.is_object()));
    if let Some(surf) = compact_console_surface(surface_src) {
        obj.insert("surface".into(), surf);
    }
    if let Some(ov) = c.get("override").and_then(Value::as_object) {
        let mut cov = serde_json::Map::new();
        for key in ["mood", "pill", "txt", "gaze", "source", "expires_in_s"] {
            if let Some(v) = ov.get(key).filter(|v| !v.is_null()) {
                cov.insert(key.into(), v.clone());
            }
        }
        if !cov.is_empty() {
            obj.insert("override".into(), Value::Object(cov));
        }
    }
    if let Some(cv) = c.get("canvas").and_then(Value::as_object) {
        let mut ccv = serde_json::Map::new();
        for key in [
            "id",
            "title",
            "subtitle",
            "source",
            "show",
            "expires_in_s",
            "ack_ok",
        ] {
            if let Some(v) = cv.get(key).filter(|v| !v.is_null()) {
                ccv.insert(key.into(), v.clone());
            }
        }
        if !ccv.is_empty() {
            obj.insert("canvas".into(), Value::Object(ccv));
        }
    }
    if let Some(events) = c.get("recent_events").and_then(Value::as_array) {
        let compact: Vec<Value> = events
            .iter()
            .take(MAX_COMPACT_CONSOLE_EVENTS)
            .filter_map(compact_console_event)
            .collect();
        if !compact.is_empty() {
            obj.insert("recent_events".into(), Value::Array(compact));
        }
    }
    (!obj.is_empty()).then_some(Value::Object(obj))
}

fn compact_acoustic_telemetry(status: &Value) -> Option<Value> {
    let ac = status.get("acoustic").and_then(Value::as_object)?;
    let mut obj = serde_json::Map::new();
    for key in [
        "state",
        "sensor",
        "channels",
        "sample_rate_hz",
        "age_ms",
        "baseline_ready",
        "baseline_rms_dbfs",
        "clipped_frames_total",
        "xruns_total",
    ] {
        if let Some(v) = ac.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.into(), v.clone());
        }
    }
    if let Some(latest) = ac.get("latest").and_then(Value::as_object) {
        for key in [
            "rms_dbfs",
            "peak_hz",
            "spectral_flux",
            "clipped",
            "analysis_channel",
        ] {
            if let Some(v) = latest.get(key).filter(|v| !v.is_null()) {
                obj.insert(key.into(), v.clone());
            }
        }
    }
    if let Some(delta) = ac.get("delta").and_then(Value::as_object) {
        for key in ["delta_rms_db", "transient"] {
            if let Some(v) = delta.get(key).filter(|v| !v.is_null()) {
                obj.insert(key.into(), v.clone());
            }
        }
    }
    (!obj.is_empty()).then_some(Value::Object(obj))
}

fn compact_camera_profile(status: &Value) -> Option<Value> {
    let cam = status
        .get("hardware")
        .and_then(|h| h.get("camera"))
        .and_then(Value::as_object)?;
    let hfov = cam
        .get("horizontal_fov_deg")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (1.0..180.0).contains(v));
    let vfov = cam
        .get("vertical_fov_deg")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (1.0..180.0).contains(v));
    let label = cam
        .get("profile_label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let pitch = cam
        .get("pose")
        .and_then(|p| p.get("pitch_deg"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());
    if hfov.is_none() && vfov.is_none() && label.is_none() && pitch.is_none() {
        return None;
    }
    let calibrated = cam
        .get("projection_calibrated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut obj = serde_json::Map::new();
    if let Some(l) = label {
        obj.insert("label".into(), json!(l));
    }
    if let Some(h) = hfov {
        obj.insert("horizontal_fov_deg".into(), json!(h));
    }
    if let Some(v) = vfov {
        obj.insert("vertical_fov_deg".into(), json!(v));
    }
    if let Some(p) = pitch {
        obj.insert("pitch_deg".into(), json!(p));
    }
    obj.insert("projection_calibrated".into(), json!(calibrated));
    Some(Value::Object(obj))
}

const MAX_DEPTH_CALIBRATION_LEN: usize = 64;
const REAR_TERRAIN_STALE_MS: u64 = 2_000;
const MAX_VITALS_TOOL_MSG_BYTES: usize = 7_600;

fn bounded_calibration_str(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty() && s.len() <= MAX_DEPTH_CALIBRATION_LEN).then(|| s.to_owned())
}

fn compact_depth_mount(v: Option<&Value>) -> Option<Value> {
    let m = v?.as_object()?;
    let mut out = serde_json::Map::new();
    for key in [
        "forward_mm",
        "height_mm",
        "yaw_right_deg",
        "pitch_down_deg",
        "roll_right_down_deg",
    ] {
        if let Some(num) = m.get(key).and_then(Value::as_f64).filter(|n| n.is_finite()) {
            out.insert(key.into(), json!(num));
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn validate_tof_raw_grid(v: Option<&Value>) -> Option<Value> {
    let rows = v?.as_array()?;
    if rows.len() != 8 {
        return None;
    }
    let mut out_rows = Vec::with_capacity(8);
    for row in rows {
        let cols = row.as_array()?;
        if cols.len() != 8 {
            return None;
        }
        let mut out_cols = Vec::with_capacity(8);
        for cell in cols {
            let mm = cell.as_u64()?;
            if mm > u64::from(u16::MAX) {
                return None;
            }
            out_cols.push(json!(mm));
        }
        out_rows.push(Value::Array(out_cols));
    }
    Some(Value::Array(out_rows))
}

fn compact_tof_cell_kinds(v: Option<&Value>) -> Option<Value> {
    let rows = v?.as_array()?;
    if rows.len() != 8 {
        return None;
    }
    let mut compact_rows = Vec::with_capacity(8);
    for row in rows {
        let cols = row.as_array()?;
        if cols.len() != 8 {
            return None;
        }
        let mut line = String::with_capacity(8);
        for cell in cols {
            let ch = match cell.as_str()? {
                "floor" => 'f',
                "low" => 'l',
                "raised" => 'r',
                "drop" => 'd',
                "none" => '.',
                _ => return None,
            };
            line.push(ch);
        }
        compact_rows.push(Value::String(line));
    }
    Some(Value::Array(compact_rows))
}

fn compact_rear_live_hazard(v: Option<&Value>) -> Option<Value> {
    let haz = v?.as_object()?;
    let mut out = serde_json::Map::new();
    for key in ["available", "tilt_applied"] {
        if let Some(b) = haz.get(key).and_then(Value::as_bool) {
            out.insert(key.into(), json!(b));
        }
    }
    for key in ["age_ms", "low_points", "drop_points"] {
        if let Some(n) = haz.get(key).and_then(Value::as_u64) {
            out.insert(key.into(), json!(n));
        }
    }
    for key in ["nearest_low_m", "nearest_drop_m"] {
        if let Some(d) = haz
            .get(key)
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && (0.0..=10.0).contains(d))
        {
            out.insert(key.into(), json!(d));
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn compact_front_depth_capability(status: &Value) -> Option<Value> {
    let fd = status
        .get("hardware")
        .and_then(|h| h.get("front_depth"))
        .and_then(Value::as_object)?;
    let enabled = fd.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let mut obj = serde_json::Map::new();
    obj.insert("enabled".into(), json!(enabled));
    obj.insert("sensor".into(), json!("DFRobot VL53L7CX 8x8 ToF"));
    if let Some(cal) = bounded_calibration_str(fd.get("calibration")) {
        obj.insert("calibration".into(), json!(cal));
    }
    if let Some(mount) = compact_depth_mount(fd.get("mount")) {
        obj.insert("mount".into(), mount);
    }
    if enabled {
        obj.insert(
            "read_hint".into(),
            json!("call get_vitals with include_terrain=true for live 8x8 depth grid and floor/drop summary"),
        );
    }
    Some(Value::Object(obj))
}

fn compact_rear_depth_capability(status: &Value) -> Option<Value> {
    let rd = status
        .get("hardware")
        .and_then(|h| h.get("rear_depth"))
        .and_then(Value::as_object)?;
    let enabled = rd.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    if !enabled {
        return None;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("enabled".into(), json!(true));
    obj.insert("sensor".into(), json!("DFRobot VL53L7CX 8x8 ToF"));
    if let Some(cal) = bounded_calibration_str(rd.get("calibration")) {
        obj.insert("calibration".into(), json!(cal));
    }
    if let Some(mount) = compact_depth_mount(rd.get("mount")) {
        obj.insert("mount".into(), mount);
    }
    obj.insert(
        "read_hint".into(),
        json!("guards reverse steps and drive against rear low obstacles/drops; live counts are in world.fusion and call get_vitals with include_terrain=true for 8x8 rear depth grid"),
    );
    Some(Value::Object(obj))
}

fn compact_rear_terrain_telemetry(rear: &Value) -> Value {
    let available = rear
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let valid = rear
        .get("stamp")
        .and_then(|s| s.get("valid"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let age_ms = rear.get("age_ms").and_then(Value::as_u64);
    let stale = age_ms.is_some_and(|a| a > REAR_TERRAIN_STALE_MS);
    let raw_grid = validate_tof_raw_grid(rear.get("depth").and_then(|d| d.get("raw_mm")));
    let kinds_grid = compact_tof_cell_kinds(rear.get("cell_kinds"));
    let live_hazard = compact_rear_live_hazard(rear.get("live_hazard"));
    let ok = available && valid && !stale && raw_grid.is_some();

    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(ok));
    obj.insert("available".into(), json!(available));
    obj.insert("valid".into(), json!(valid));
    obj.insert("stale".into(), json!(stale));
    if let Some(age) = age_ms {
        obj.insert("age_ms".into(), json!(age));
    }
    if let Some(reason) = rear
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 160)
    {
        obj.insert("reason".into(), json!(reason));
    } else if !ok {
        let diag = if !available {
            "rear ToF unavailable"
        } else if !valid {
            "latest rear ToF frame invalid"
        } else if stale {
            "rear ToF frame stale"
        } else {
            "malformed rear ToF 8x8 grid"
        };
        obj.insert("reason".into(), json!(diag));
    }
    if let Some(haz) = live_hazard {
        obj.insert("live_hazard".into(), haz);
    }
    if ok {
        if let Some(raw_mm) = raw_grid {
            obj.insert("raw_mm".into(), raw_mm);
            obj.insert(
                "grid_note".into(),
                json!("upright rear-facing 8x8 mm (row 0 top/far to row 7 bottom/near-floor; 4000=no return); cell_kinds: f=floor l=low r=raised d=drop .=none"),
            );
        }
        if let Some(kinds) = kinds_grid {
            obj.insert("cell_kinds".into(), kinds);
        }
    }
    Value::Object(obj)
}

fn encoded_vitals_tool_message_bytes(out: &Value) -> usize {
    playtime_engine::tool_message_encoded_size("get_vitals", out) as usize
}

fn fit_vitals_to_budget(out: &mut Value) {
    if encoded_vitals_tool_message_bytes(out) <= MAX_VITALS_TOOL_MSG_BYTES {
        return;
    }
    let Some(root) = out.as_object_mut() else {
        return;
    };
    // 1. Strip explanatory prose hints first while keeping all measurements intact.
    for (section, key) in [
        ("front_depth", "read_hint"),
        ("rear_depth", "read_hint"),
        ("front_terrain", "grid_note"),
        ("rear_terrain", "grid_note"),
    ] {
        if let Some(obj) = root.get_mut(section).and_then(Value::as_object_mut) {
            obj.remove(key);
        }
    }
    if encoded_vitals_tool_message_bytes(&Value::Object(root.clone())) <= MAX_VITALS_TOOL_MSG_BYTES
    {
        return;
    }
    // 2. N3: Trim older recent_steps history FIRST so recent pet/bump/lift console events survive.
    for keep in [3usize, 1, 0] {
        if let Some(arr) = root.get_mut("recent_steps").and_then(Value::as_array_mut)
            && arr.len() > keep
        {
            let drop_n = arr.len() - keep;
            arr.drain(..drop_n);
            if keep == 0 {
                root.remove("recent_steps");
            }
        }
        if encoded_vitals_tool_message_bytes(&Value::Object(root.clone()))
            <= MAX_VITALS_TOOL_MSG_BYTES
        {
            return;
        }
    }
    // 2b. Trim console override / older event tail only after older steps are gone, keeping
    //     up to 2 newest console events as long as possible.
    if let Some(console) = root.get_mut("console").and_then(Value::as_object_mut) {
        console.remove("override");
    }
    if encoded_vitals_tool_message_bytes(&Value::Object(root.clone())) <= MAX_VITALS_TOOL_MSG_BYTES
    {
        return;
    }
    if let Some(console) = root.get_mut("console").and_then(Value::as_object_mut)
        && let Some(arr) = console
            .get_mut("recent_events")
            .and_then(Value::as_array_mut)
        && arr.len() > 2
    {
        arr.truncate(2);
    }
    if encoded_vitals_tool_message_bytes(&Value::Object(root.clone())) <= MAX_VITALS_TOOL_MSG_BYTES
    {
        return;
    }
    // 3. Drop static mount geometry dicts (calibration label remains).
    for section in ["front_depth", "rear_depth"] {
        if let Some(obj) = root.get_mut(section).and_then(Value::as_object_mut) {
            obj.remove("mount");
        }
    }
    if encoded_vitals_tool_message_bytes(&Value::Object(root.clone())) <= MAX_VITALS_TOOL_MSG_BYTES
    {
        return;
    }
    // 4. Drop raw 8x8 millimeter grids while preserving compact classifications,
    //    forward_zones_m, floor_transition, live_hazard, and world.fusion summaries.
    for (section, key) in [
        ("rear_terrain", "raw_mm"),
        ("front_terrain", "raw_mm"),
        ("rear_terrain", "cell_kinds"),
    ] {
        if let Some(obj) = root.get_mut(section).and_then(Value::as_object_mut) {
            obj.remove(key);
        }
        if encoded_vitals_tool_message_bytes(&Value::Object(root.clone()))
            <= MAX_VITALS_TOOL_MSG_BYTES
        {
            return;
        }
    }
    // 5. Last resort: trim non-safety telemetry panels so safety/power/fusion always survive.
    for key in ["acoustic", "host", "last_step"] {
        root.remove(key);
        if encoded_vitals_tool_message_bytes(&Value::Object(root.clone()))
            <= MAX_VITALS_TOOL_MSG_BYTES
        {
            return;
        }
    }
}

fn compact_terrain_telemetry(terrain: &Value) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(true));
    if let Some(summary) = terrain.get("summary").and_then(Value::as_object) {
        for key in [
            "state",
            "age_ms",
            "finding",
            "supported",
            "low",
            "raised",
            "nearest_low_mm",
            "tilt",
            "tilt_error",
        ] {
            if let Some(v) = summary.get(key).filter(|v| !v.is_null()) {
                obj.insert(key.into(), v.clone());
            }
        }
    }
    if let Some(raw_mm) = terrain.get("depth").and_then(|d| d.get("raw_mm")) {
        obj.insert("raw_mm".into(), raw_mm.clone());
        obj.insert(
            "grid_note".into(),
            json!("8x8 millimeter ranges: row 0 top/far to row 7 bottom/near-floor (4000 = no return / far)"),
        );
    }
    if let Some(zones) = survey::forward_zones_from_live_terrain(terrain) {
        obj.insert("forward_zones_m".into(), zones);
    }
    if let Some(ft) = survey::floor_transition_from_live_terrain(terrain) {
        obj.insert("floor_transition".into(), ft);
    }
    Value::Object(obj)
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct VitalsMotionSnapshot {
    uptime_s: Option<f64>,
    ticks_l: Option<i64>,
    ticks_r: Option<i64>,
    odl_cm: Option<f64>,
    odr_cm: Option<f64>,
    last_step_id: Option<u64>,
    roam_id: Option<u64>,
    roam_distance_m: Option<f64>,
}

fn experience_path_for_notes(notes_path: &Path) -> Option<PathBuf> {
    let parent = notes_path.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(parent.join("mouse-experience.json"))
}

fn load_persisted_experience(notes_path: &Path) -> std::collections::VecDeque<Value> {
    let Some(path) = experience_path_for_notes(notes_path) else {
        return Default::default();
    };
    let Ok(bytes) = fs::read(path) else {
        return Default::default();
    };
    let Ok(items) = serde_json::from_slice::<Vec<Value>>(&bytes) else {
        return Default::default();
    };
    let skip = items.len().saturating_sub(8);
    items.into_iter().skip(skip).collect()
}

fn compact_step_summary(step: &serde_json::Map<String, Value>) -> Option<Value> {
    let mut summary = json!({
        "step_id": step.get("step_id"),
        "move_spec": step.get("move_spec").or_else(|| step.get("move")),
        "stop_reason": step.get("stop_reason"),
        "travel_cm": step.get("travel_cm"),
        "gyro_deg": step.get("gyro_deg"),
        "duration_ms": step.get("duration_ms"),
        "settled_at_rest": step.get("settled_at_rest").or_else(|| step.get("settled")),
        "final_heading_error_deg": step.get("final_heading_error_deg"),
        "nudge_ticks": step.get("nudge_ticks"),
        "path_splices": step.get("path_splices"),
        "veto_detail": step.get("veto_detail"),
        "replaced_by_step_id": step.get("replaced_by_step_id"),
        "start_pose": step.get("start_pose"),
        "end_pose": step.get("end_pose"),
    });
    if let Some(obj) = summary.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
        if obj.is_empty() {
            return None;
        }
    }
    Some(summary)
}

const MAX_COMPACT_RECENT_STEPS: usize = 6;

fn compact_world_summary(world: &Value) -> Value {
    let mut compact_world = world.clone();
    if let Some(fusion) = compact_world
        .get_mut("fusion")
        .and_then(Value::as_object_mut)
    {
        fusion.remove("low_points_body_m");
        fusion.remove("drop_points_body_m");
        fusion.remove("rear_low_points_body_m");
        fusion.remove("rear_drop_points_body_m");
    }
    if let Some(arr) = compact_world
        .get("tactile_obstacles")
        .and_then(Value::as_array)
    {
        // N3: Rank tactile obstacles newest/freshest first before applying the 12-item cap so
        // the most recent impacts survive when more than 12 obstacles exist.
        let mut parsed: Vec<((u64, u64, u64), Value)> = arr
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                let id = obj.get("id")?.as_u64()?;
                let x_m = obj.get("x_m")?.as_f64().filter(|v| v.is_finite())?;
                let y_m = obj.get("y_m")?.as_f64().filter(|v| v.is_finite())?;
                let radius_m = obj
                    .get("radius_m")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.08);
                let exp = obj
                    .get("expires_mono_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let created = obj
                    .get("created_mono_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Some((
                    (exp, created, id),
                    json!({
                        "id": id,
                        "x_m": round2(x_m),
                        "y_m": round2(y_m),
                        "radius_m": round2(radius_m),
                        "dir": obj.get("dir").and_then(Value::as_str).unwrap_or("bump"),
                        "peak_mg": obj.get("peak_mg").and_then(Value::as_u64).unwrap_or(0),
                        "hits": obj.get("hits").and_then(Value::as_u64).unwrap_or(1),
                    }),
                ))
            })
            .collect();
        parsed.sort_by(|a, b| b.0.cmp(&a.0));
        let total = parsed.len();
        let trimmed: Vec<Value> = parsed
            .into_iter()
            .take(MAX_COMPACT_TACTILE_OBSTACLES)
            .map(|(_, v)| v)
            .collect();
        if let Some(w_obj) = compact_world.as_object_mut() {
            if trimmed.is_empty() {
                w_obj.remove("tactile_obstacles");
            } else {
                w_obj.insert("tactile_obstacles".into(), Value::Array(trimmed));
                if total > MAX_COMPACT_TACTILE_OBSTACLES {
                    w_obj.insert(
                        "more_tactile_obstacles".into(),
                        json!(total - MAX_COMPACT_TACTILE_OBSTACLES),
                    );
                }
            }
        }
    }
    compact_world
}

fn compact_recent_steps(motion: &Value) -> Option<Value> {
    let arr = motion.get("recent_steps")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let skip = arr.len().saturating_sub(MAX_COMPACT_RECENT_STEPS);
    let items: Vec<Value> = arr
        .iter()
        .skip(skip)
        .filter_map(|v| v.as_object().and_then(compact_step_summary))
        .collect();
    (!items.is_empty()).then_some(Value::Array(items))
}

impl VitalsMotionSnapshot {
    fn from_status(status: &Value) -> Self {
        Self {
            uptime_s: status["uptime_s"].as_f64(),
            ticks_l: status["last_telemetry"]["el_ticks"]
                .as_i64()
                .or_else(|| status["esp32"]["ticks_l"].as_i64()),
            ticks_r: status["last_telemetry"]["er_ticks"]
                .as_i64()
                .or_else(|| status["esp32"]["ticks_r"].as_i64()),
            odl_cm: status["last_telemetry"]["odl_cm"].as_f64(),
            odr_cm: status["last_telemetry"]["odr_cm"].as_f64(),
            last_step_id: status["motion"]["last_step"]["step_id"].as_u64(),
            roam_id: status["motion"]["roam"]["id"].as_u64(),
            roam_distance_m: status["motion"]["roam"]["distance_m"].as_f64(),
        }
    }

    fn has_motion_counters(&self) -> bool {
        self.ticks_l.is_some()
            || self.ticks_r.is_some()
            || self.odl_cm.is_some()
            || self.odr_cm.is_some()
            || self.last_step_id.is_some()
            || self.roam_id.is_some()
    }

    fn load(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = write_atomic(path, &bytes);
        }
    }

    fn delta_since(&self, prev: &Self, allow_motion: bool) -> Option<Value> {
        if let (Some(cur_u), Some(prev_u)) = (self.uptime_s, prev.uptime_s)
            && cur_u + 0.5 < prev_u
        {
            return None;
        }
        let elapsed_s = match (self.uptime_s, prev.uptime_s) {
            (Some(c), Some(p)) if c >= p => Some(((c - p) * 10.0).round() / 10.0),
            _ => None,
        };
        let delta_ticks = match (self.ticks_l, prev.ticks_l, self.ticks_r, prev.ticks_r) {
            (Some(cl), Some(pl), Some(cr), Some(pr)) => Some((cl - pl, cr - pr)),
            _ => None,
        };
        let delta_odl = self
            .odl_cm
            .zip(prev.odl_cm)
            .map(|(c, p)| ((c - p) * 10.0).round() / 10.0);
        let delta_odr = self
            .odr_cm
            .zip(prev.odr_cm)
            .map(|(c, p)| ((c - p) * 10.0).round() / 10.0);
        let new_steps = match (self.last_step_id, prev.last_step_id) {
            (Some(c), Some(p)) if c >= p => Some(c - p),
            (Some(c), None) if c > 0 => Some(c),
            _ => None,
        };
        let roam_changed = match (self.roam_id, prev.roam_id) {
            (Some(c), Some(p)) if c != p => true,
            (Some(_), None) => true,
            _ => self
                .roam_distance_m
                .zip(prev.roam_distance_m)
                .is_some_and(|(c, p)| (c - p).abs() >= 0.01),
        };
        let moved = delta_ticks.is_some_and(|(l, r)| l.abs() >= 15 || r.abs() >= 15)
            || delta_odl.is_some_and(|d| d.abs() >= 0.5)
            || delta_odr.is_some_and(|d| d.abs() >= 0.5)
            || new_steps.is_some_and(|n| n > 0)
            || roam_changed;
        let note = if moved && !allow_motion {
            "wheels or chassis moved since last check while chat motion is disarmed — another controller/session or manual movement is driving Mouse"
        } else if moved {
            "wheels or chassis moved since last check"
        } else {
            "no wheel or step motion detected since last check"
        };
        let mut out = json!({
            "moved": moved,
            "note": note,
        });
        if let Some(s) = elapsed_s {
            out["elapsed_s"] = json!(s);
        }
        if let Some((dl, dr)) = delta_ticks {
            out["delta_ticks"] = json!({"left": dl, "right": dr});
        }
        if let (Some(dl), Some(dr)) = (delta_odl, delta_odr) {
            out["delta_odometer_cm"] = json!({"left": dl, "right": dr});
        }
        if let Some(n) = new_steps {
            out["new_steps"] = json!(n);
        }
        if roam_changed {
            out["roam_changed"] = json!(true);
        }
        Some(out)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

/// Extract JPEG (width, height) from SOF0/SOF1/SOF2 markers.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 9 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if len < 2 || i + len > bytes.len() {
            break;
        }
        if matches!(marker, 0xC0..=0xC3) && len >= 7 {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        i += len;
    }
    None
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

    struct ScriptedModel {
        replies: VecDeque<ModelResponse>,
        seen_requests: Vec<playtime_engine::ModelRequest>,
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
            let EffectKind::Model(req) = &effect.kind else {
                return Outcome::Failed("unexpected non-model effect".into());
            };
            self.seen_requests.push(req.clone());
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

    #[tokio::test]
    async fn simulated_mouse_enforces_charger_veto_and_returns_distinct_pan_images() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-unit-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("mouse-notes.md");
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        // Charging rover with allow_motion=true MUST still veto step.
        let mut ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: true,
                ..Default::default()
            }),
            true,
            notes.clone(),
        )
        .unwrap();
        let Outcome::Tool(step_veto) = ws
            .execute_tool(
                &ToolRequest {
                    name: "step".into(),
                    arguments: json!({"kind": "forward", "distance_m": 0.15}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(step_veto["vetoed"], true);
        assert_eq!(step_veto["reason"], "tether_not_disconnected");

        // Discharging estimate with UNKNOWN tether MUST ALSO veto step!
        let mut unknown_tether_ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "unknown".into(),
                ..Default::default()
            }),
            true,
            notes.clone(),
        )
        .unwrap();
        let Outcome::Tool(unknown_veto) = unknown_tether_ws
            .execute_tool(
                &ToolRequest {
                    name: "step".into(),
                    arguments: json!({"kind": "forward", "distance_m": 0.15}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(unknown_veto["vetoed"], true);
        assert_eq!(unknown_veto["reason"], "tether_not_disconnected");

        // Look left vs right returns distinct valid PNGs.
        let Outcome::ToolWithImages {
            images: left_imgs, ..
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "look".into(),
                    arguments: json!({"pan_deg": -60.0}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected ToolWithImages");
        };
        let Outcome::ToolWithImages {
            images: right_imgs, ..
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "look".into(),
                    arguments: json!({"pan_deg": 60.0}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected ToolWithImages");
        };
        assert_ne!(left_imgs[0].sha256, right_imgs[0].sha256);

        // Even when unplugged and armed, translations need a near-floor view.
        let mut free_ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                ..Default::default()
            }),
            true,
            notes,
        )
        .unwrap();
        let request = ToolRequest {
            name: "step".into(),
            arguments: json!({"kind":"forward","distance_m":0.15}),
        };
        let Outcome::Tool(parked) = free_ws
            .execute_tool(&request, deadline, cancel.clone())
            .await
        else {
            panic!()
        };
        assert_eq!(parked["reason"], "visual_inspection_required");
        let _ = free_ws
            .execute_tool(
                &ToolRequest {
                    name: "panorama".into(),
                    arguments: parked["arguments"].clone(),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(moved) = free_ws.execute_tool(&request, deadline, cancel).await else {
            panic!("expected tool result");
        };
        assert_eq!(moved["ok"], true);
        assert_eq!(moved["settled"], true);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mouse_harness_runs_multimodal_turn_and_persists_resumable_session() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-session-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let session_dir = dir.join("session");
        let notes = dir.join("mouse-notes.md");
        let ws = Arc::new(Mutex::new(
            MouseWorkspace::open(
                MouseTarget::Simulated(SimMouseConfig::default()),
                false,
                notes.clone(),
            )
            .unwrap(),
        ));
        let config = ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("1".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.mouse_instructions(),
            inventory: ws.lock().await.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::MouseV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 42,
                limits: CommonLimits {
                    wall_seconds: 120.try_into().unwrap(),
                    generated_tokens: 4096.try_into().unwrap(),
                    tokens_per_call: 512.try_into().unwrap(),
                    context_tokens: 32768.try_into().unwrap(),
                    model_seconds: 60.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 16384.try_into().unwrap(),
                    log_bytes: (4 * 1024 * 1024).try_into().unwrap(),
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
        let session = Session::create(&session_dir, config.clone()).unwrap();
        let scripted = ScriptedModel {
            replies: VecDeque::from([
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"function": {"name": "get_vitals", "arguments": {}}},
                            {"function": {"name": "look", "arguments": {"pan_deg": 0.0}}},
                            {"function": {"name": "get_map_image", "arguments": {}}}
                        ]
                    }),
                    done: true,
                    generated_tokens: Some(25),
                    prompt_tokens: Some(400),
                },
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"function": {"name": "update_notes", "arguments": {"content": "# Room\n- Charging on dock; red box ahead."}}}
                        ]
                    }),
                    done: true,
                    generated_tokens: Some(20),
                    prompt_tokens: Some(1600),
                },
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "I am charging at 12.18V and see a red box ahead; I have updated my notes."
                    }),
                    done: true,
                    generated_tokens: Some(24),
                    prompt_tokens: Some(1700),
                },
            ]),
            seen_requests: Vec::new(),
        };
        let effects = Arc::new(Mutex::new(MouseEffects {
            inner: scripted,
            workspace: ws,
        }));
        let (tx, _rx) = runtime::events();
        let completed = runtime::run_turn(
            session,
            "Check your vitals, look ahead, and save a note.".into(),
            effects.clone(),
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(completed.result.reason, StopReason::AgentFinished);
        assert!(completed.session.is_some());
        assert!(
            fs::read_to_string(&notes)
                .unwrap()
                .contains("red box ahead")
        );
        // Verify the model received the multimodal image part from `look`.
        let guard = effects.lock().await;
        let second_req = &guard.inner.seen_requests[1];
        let look_msg = second_req
            .messages
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_name"] == "look")
            .expect("look tool message");
        assert_eq!(look_msg["content"][1]["type"], "image");
        assert_eq!(look_msg["content"][1]["media_type"], "image/png");
        let map = second_req
            .messages
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_name"] == "get_map_image")
            .expect("map tool message");
        assert_eq!(map["content"][1]["media_type"], "image/png");
        assert!(
            map["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("experience")
        );
        for name in [
            "get_map_image",
            "locate_object",
            "record_landmark",
            "move_path",
            "navigate_to_viewpoint",
            "goto",
            "orbit_landmark",
            "drive_around",
        ] {
            assert!(
                ToolProfile::MouseV1
                    .tools(false)
                    .iter()
                    .any(|t| t["function"]["name"] == name)
            );
        }
        drop(guard);
        drop(completed.session);
        // Reopen the saved session cleanly from disk to verify checkpoint integrity.
        let reopened = Session::open(&session_dir, &config).unwrap();
        assert!(reopened.checkpoint().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn armed_32k_mouse_admission_and_whole_batch_planner_rejection() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-32k-armed-session-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let session_dir = dir.join("session");
        // Realistic long notes path and 340+ byte operator mission under armed 32K + 1024/1024/16384 reserves.
        let notes = dir
            .join("workspaces")
            .join("living-room-arena")
            .join("persistent-mouse-observations.md");
        let sim_cfg = SimMouseConfig {
            charging: false,
            tether_state: "disconnected".into(),
            ..SimMouseConfig::default()
        };
        let ws = Arc::new(Mutex::new(
            MouseWorkspace::open(MouseTarget::Simulated(sim_cfg), true, notes.clone()).unwrap(),
        ));
        let config = ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("1".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.mouse_instructions(),
            inventory: ws.lock().await.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::MouseV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 42,
                limits: CommonLimits {
                    wall_seconds: 120.try_into().unwrap(),
                    generated_tokens: 4096.try_into().unwrap(),
                    tokens_per_call: 1024.try_into().unwrap(),
                    context_tokens: 32768.try_into().unwrap(),
                    model_seconds: 60.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 16384.try_into().unwrap(),
                    log_bytes: (4 * 1024 * 1024).try_into().unwrap(),
                },
                workshop: None,
                scratchpad: false,
            },
            compaction: CompactionSettings {
                allow_finish_run: false,
                summary_tokens: 1024.try_into().unwrap(),
                ..Default::default()
            },
        };
        let session = Session::create(&session_dir, config).unwrap();
        // Batch 1 contains an invalid planner call (radius_m > 0.6) alongside a valid pivot step.
        // Engine admission must reject the entire batch so ZERO wheel motion executes!
        let scripted = ScriptedModel {
            replies: VecDeque::from([
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"function": {"name": "orbit_landmark", "arguments": {"landmark": "bottle", "radius_m": 1.0, "dry_run": true}}},
                            {"function": {"name": "step", "arguments": {"kind": "pivot", "angle_deg": 30.0}}}
                        ]
                    }),
                    done: true,
                    generated_tokens: Some(30),
                    prompt_tokens: Some(1200),
                },
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "Understood; staying parked after invalid tool arguments."
                    }),
                    done: true,
                    generated_tokens: Some(16),
                    prompt_tokens: Some(1300),
                },
            ]),
            seen_requests: Vec::new(),
        };
        let effects = Arc::new(Mutex::new(MouseEffects {
            inner: scripted,
            workspace: ws.clone(),
        }));
        let long_mission = "Survey the living room floor carefully around the coffee table, inspect any low cardboard boxes or glass bottles before planning a route, check battery voltage and physical tether status first, record any hazards you measure as keep-outs on the map, and report your observations clearly without touching obstacles or driving blindly into uninspected floor areas. Check rear clearance too and note any landmarks you see along the rug boundary before turning.";
        assert!(long_mission.len() >= 440);
        let (tx, _rx) = runtime::events();
        let completed = runtime::run_turn(
            session,
            long_mission.into(),
            effects,
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(completed.result.reason, StopReason::AgentFinished);
        assert_eq!(
            ws.lock().await.sim.as_ref().unwrap().steps_executed,
            0,
            "invalid planner call in mixed batch must reject whole batch before executing valid pivot"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn allow_motion_toggles_mid_session_without_changing_binding_or_inventory() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-midchat-arm-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let notes = dir.join("mouse-notes.md");
        let session_dir = dir.join("session");

        let make_target = || {
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                ..Default::default()
            })
        };
        let ws_disarmed = MouseWorkspace::open(make_target(), false, notes.clone()).unwrap();
        let ws_armed = MouseWorkspace::open(make_target(), true, notes.clone()).unwrap();
        assert_eq!(ws_disarmed.binding(), ws_armed.binding());
        assert_eq!(ws_disarmed.inventory(), ws_armed.inventory());

        let make_cfg = |ws: &MouseWorkspace| ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("1".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.mouse_instructions(),
            inventory: ws.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::MouseV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 42,
                limits: CommonLimits {
                    wall_seconds: 120.try_into().unwrap(),
                    generated_tokens: 4096.try_into().unwrap(),
                    tokens_per_call: 1024.try_into().unwrap(),
                    context_tokens: 65536.try_into().unwrap(),
                    model_seconds: 60.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 16384.try_into().unwrap(),
                    log_bytes: (4 * 1024 * 1024).try_into().unwrap(),
                },
                workshop: None,
                scratchpad: false,
            },
            compaction: CompactionSettings {
                allow_finish_run: false,
                summary_tokens: 1024.try_into().unwrap(),
                ..Default::default()
            },
        };

        let cfg_turn1 = make_cfg(&ws_disarmed);
        let cfg_turn2 = make_cfg(&ws_armed);
        assert_eq!(
            cfg_turn1.fingerprint().unwrap(),
            cfg_turn2.fingerprint().unwrap()
        );

        // Turn 1: disarmed session stays parked and reports allow_motion_flag=false.
        let ws1 = Arc::new(Mutex::new(ws_disarmed));
        let session1 = Session::create(&session_dir, cfg_turn1).unwrap();
        let effects1 = Arc::new(Mutex::new(MouseEffects {
            inner: ScriptedModel {
                replies: VecDeque::from([
                    ModelResponse {
                        message: json!({
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {"function": {"name": "get_vitals", "arguments": {}}},
                                {"function": {"name": "step", "arguments": {"kind": "pivot", "angle_deg": 30.0}}}
                            ]
                        }),
                        done: true,
                        generated_tokens: Some(20),
                        prompt_tokens: Some(500),
                    },
                    ModelResponse {
                        message: json!({
                            "role": "assistant",
                            "content": "Motion is disarmed, staying parked."
                        }),
                        done: true,
                        generated_tokens: Some(10),
                        prompt_tokens: Some(600),
                    },
                ]),
                seen_requests: Vec::new(),
            },
            workspace: ws1.clone(),
        }));
        let (tx1, _rx1) = runtime::events();
        let done1 = runtime::run_turn(
            session1,
            "Pivot right 30 degrees".into(),
            effects1,
            tx1,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(done1.result.reason, StopReason::AgentFinished);
        assert_eq!(ws1.lock().await.sim.as_ref().unwrap().steps_executed, 0);
        drop(done1.session);

        // Turn 2: reopen the EXACT SAME session directory with allow_motion=true -> wheel step runs.
        let ws2 = Arc::new(Mutex::new(ws_armed));
        let session2 = Session::open(&session_dir, &cfg_turn2).unwrap();
        let effects2 = Arc::new(Mutex::new(MouseEffects {
            inner: ScriptedModel {
                replies: VecDeque::from([
                    ModelResponse {
                        message: json!({
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {"function": {"name": "get_vitals", "arguments": {}}},
                                {"function": {"name": "step", "arguments": {"kind": "pivot", "angle_deg": 30.0}}}
                            ]
                        }),
                        done: true,
                        generated_tokens: Some(20),
                        prompt_tokens: Some(700),
                    },
                    ModelResponse {
                        message: json!({
                            "role": "assistant",
                            "content": "Pivoted right 30 degrees."
                        }),
                        done: true,
                        generated_tokens: Some(10),
                        prompt_tokens: Some(800),
                    },
                ]),
                seen_requests: Vec::new(),
            },
            workspace: ws2.clone(),
        }));
        let (tx2, _rx2) = runtime::events();
        let done2 = runtime::run_turn(
            session2,
            "Armed now, go ahead and pivot.".into(),
            effects2,
            tx2,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(done2.result.reason, StopReason::AgentFinished);
        assert_eq!(ws2.lock().await.sim.as_ref().unwrap().steps_executed, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_recent_steps_caps_to_latest_six_entries() {
        let steps: Vec<Value> = (1..=20)
            .map(|id| {
                json!({
                    "step_id": id,
                    "move_spec": format!("forward:0.{id:02}"),
                    "stop_reason": "target_reached",
                    "travel_cm": id as f64,
                })
            })
            .collect();
        let compact = compact_recent_steps(&json!({"recent_steps": steps}))
            .expect("expected compacted recent_steps");
        let arr = compact.as_array().unwrap();
        assert_eq!(arr.len(), MAX_COMPACT_RECENT_STEPS);
        assert_eq!(arr.first().unwrap()["step_id"], 15);
        assert_eq!(arr.last().unwrap()["step_id"], 20);
    }

    #[test]
    fn compact_world_and_rear_depth_strip_raw_point_arrays_and_summarize_rear_tof() {
        let world = json!({
            "pose": {"x_m": 0.0, "y_m": 0.0, "heading_deg": 0.0},
            "fusion": {
                "live_tof_available": true,
                "live_tof_low_points": 2,
                "low_points_body_m": [[0.0, 0.30, 0.06], [0.04, 0.31, 0.06]],
                "drop_points_body_m": [],
                "rear_tof_available": true,
                "rear_tof_age_ms": 22,
                "rear_tof_tilt_applied": true,
                "rear_tof_low_points": 4,
                "rear_tof_drop_points": 0,
                "nearest_rear_tof_low_m": 0.29,
                "rear_low_points_body_m": [[0.0, -0.29, 0.06]],
                "rear_drop_points_body_m": [[0.0, -0.25, -0.14]]
            }
        });
        let compact = compact_world_summary(&world);
        let fusion = compact["fusion"].as_object().unwrap();
        assert!(!fusion.contains_key("low_points_body_m"));
        assert!(!fusion.contains_key("drop_points_body_m"));
        assert!(!fusion.contains_key("rear_low_points_body_m"));
        assert!(!fusion.contains_key("rear_drop_points_body_m"));
        assert_eq!(fusion["rear_tof_available"], true);
        assert_eq!(fusion["rear_tof_low_points"], 4);
        assert_eq!(fusion["nearest_rear_tof_low_m"], 0.29);

        let status_enabled = json!({
            "sensor_rig": "centered",
            "hardware": {
                "front_depth": {"enabled": true},
                "rear_depth": {
                    "enabled": true,
                    "calibration": "mouse_r02_rear_15_v1",
                    "mount": {"forward_mm": -104.2, "height_mm": 109.0, "yaw_right_deg": 180.0, "pitch_down_deg": 15.0, "roll_right_down_deg": 0.0}
                }
            }
        });
        let id = compact_hardware_identity(&status_enabled, CameraMount::Fixed).unwrap();
        assert_eq!(id["rear_depth"], "DFRobot VL53L7CX 8x8 ToF");
        let rd = compact_rear_depth_capability(&status_enabled).unwrap();
        assert_eq!(rd["enabled"], true);
        assert_eq!(rd["calibration"], "mouse_r02_rear_15_v1");

        let status_disabled = json!({
            "hardware": {
                "rear_depth": {"enabled": false}
            }
        });
        assert!(compact_rear_depth_capability(&status_disabled).is_none());

        let raw_grid = [[250u16; 8]; 8];
        let kinds_grid = [["floor"; 8]; 8];
        let rear_ok = compact_rear_terrain_telemetry(&json!({
            "available": true,
            "age_ms": 33,
            "stamp": {"valid": true, "seq": 12},
            "depth": {"raw_mm": raw_grid},
            "cell_kinds": kinds_grid,
            "live_hazard": {"available": true, "low_points": 0, "drop_points": 0}
        }));
        assert_eq!(rear_ok["ok"], true);
        assert_eq!(rear_ok["valid"], true);
        assert_eq!(rear_ok["stale"], false);
        assert_eq!(rear_ok["age_ms"], 33);
        assert!(rear_ok["raw_mm"].is_array());
        assert_eq!(rear_ok["cell_kinds"][0], "ffffffff");

        // B1: invalid frame (valid=false) must NOT report ok=true or expose zero grid / grid_note.
        let zero_grid = [[0u16; 8]; 8];
        let rear_invalid = compact_rear_terrain_telemetry(&json!({
            "available": true,
            "age_ms": 20,
            "stamp": {"valid": false, "seq": 13},
            "depth": {"raw_mm": zero_grid},
            "cell_kinds": kinds_grid,
            "live_hazard": {"available": false, "low_points": 0, "drop_points": 0}
        }));
        assert_eq!(rear_invalid["ok"], false);
        assert_eq!(rear_invalid["valid"], false);
        assert!(rear_invalid.get("raw_mm").is_none());
        assert!(rear_invalid.get("grid_note").is_none());

        // B1: stale frame (> 2000 ms) must report stale=true, ok=false and suppress stale grid.
        let rear_stale = compact_rear_terrain_telemetry(&json!({
            "available": true,
            "age_ms": 4_500,
            "stamp": {"valid": true, "seq": 14},
            "depth": {"raw_mm": raw_grid},
            "cell_kinds": kinds_grid,
            "live_hazard": {"available": false, "low_points": 0, "drop_points": 0}
        }));
        assert_eq!(rear_stale["ok"], false);
        assert_eq!(rear_stale["stale"], true);
        assert!(rear_stale.get("raw_mm").is_none());

        // B1: malformed raw_mm=null must report ok=false and suppress grid_note.
        let rear_bad_grid = compact_rear_terrain_telemetry(&json!({
            "available": true,
            "age_ms": 20,
            "stamp": {"valid": true, "seq": 15},
            "depth": {"raw_mm": null}
        }));
        assert_eq!(rear_bad_grid["ok"], false);
        assert!(rear_bad_grid.get("grid_note").is_none());

        // N2: oversized non-string calibration and arbitrary extra mount keys are ignored.
        let huge = "x".repeat(17_000);
        let status_oversized = json!({
            "hardware": {
                "rear_depth": {
                    "enabled": true,
                    "calibration": {"blob": huge},
                    "mount": {"forward_mm": -104.2, "junk": "ignored"}
                }
            }
        });
        let rd_clean = compact_rear_depth_capability(&status_oversized).unwrap();
        assert!(rd_clean.get("calibration").is_none());
        assert!(rd_clean["mount"].get("junk").is_none());
        assert_eq!(rd_clean["mount"]["forward_mm"], -104.2);

        let rear_unavail = compact_rear_terrain_telemetry(&json!({
            "available": false,
            "reason": "no rear ToF frames received yet"
        }));
        assert_eq!(rear_unavail["ok"], false);
        assert_eq!(rear_unavail["reason"], "no rear ToF frames received yet");
        assert!(rear_unavail.get("raw_mm").is_none());
    }

    #[tokio::test]
    async fn sim_reset_preserves_physical_pose_camera_and_keepouts_and_console_ttl_expires() {
        // B3 + N2 + N5: Simulated reset_map keeps physical pose, camera image invariance,
        // and rear keep-out vetoes, clears pre-reset visual sightlines, and simulated console
        // overrides expire on TTL and surface through get_vitals.
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-sim-reset-console-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("mouse-notes.md");
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        let mut ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig {
                charging: false,
                tether_state: "disconnected".into(),
                ..Default::default()
            }),
            true,
            notes.clone(),
        )
        .unwrap();

        // 1. Pivot 90 deg, capture camera before reset, pin keep-out 40 cm behind rover.
        let _ = ws
            .execute_tool(
                &ToolRequest {
                    name: "step".into(),
                    arguments: json!({"kind": "pivot", "angle_deg": 90.0}),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::ToolWithImages {
            result: look_before,
            images: imgs_before,
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "look".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected look image");
        };
        let v1_id = look_before["view_id"].as_str().unwrap().to_owned();
        let _ = ws
            .execute_tool(
                &ToolRequest {
                    name: "record_landmark".into(),
                    arguments: json!({
                        "name": "rear_box",
                        "dx_m": -0.40,
                        "dy_m": 0.0,
                        "radius_m": 0.12,
                        "low_obstacle": true
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(rev_before) = ws
            .execute_tool(
                &ToolRequest {
                    name: "step".into(),
                    arguments: json!({"kind": "reverse", "distance_m": 0.15}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool");
        };
        assert_eq!(rev_before["reason"], "obstacle_veto");

        // 2. Mark pose_uncertain, call reset_map -> physical pose, camera, and rear keep-out veto
        //    must stay invariant while pre-reset views drop from space.recent_views!
        ws.sim.as_mut().unwrap().pose_uncertain = true;
        let Outcome::Tool(reset_res) = ws
            .execute_tool(
                &ToolRequest {
                    name: "reset_map".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected reset_map tool");
        };
        assert_eq!(reset_res["ok"], true);
        assert_eq!(reset_res["pose_uncertain"], false);

        let Outcome::Tool(rev_after) = ws
            .execute_tool(
                &ToolRequest {
                    name: "step".into(),
                    arguments: json!({"kind": "reverse", "distance_m": 0.15}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected reverse after reset");
        };
        assert_eq!(
            rev_after["reason"], "obstacle_veto",
            "B3: reverse into retained keep-out must still veto after simulated reset_map"
        );

        let Outcome::ToolWithImages {
            images: imgs_after, ..
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "look".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected post-reset look");
        };
        assert_eq!(
            imgs_before[0].sha256, imgs_after[0].sha256,
            "B3: simulated camera image must be invariant across reset_map"
        );

        // N2: Recalling pre-reset view marks historical_map_frame=true; space.recent_views only
        //     shows post-reset epoch views (not v1).
        let Outcome::ToolWithImages {
            result: recalled, ..
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "recall_view".into(),
                    arguments: json!({"view_id": v1_id}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected recalled view");
        };
        assert_eq!(recalled["historical_map_frame"], true);
        let Outcome::ToolWithImages {
            result: map_after, ..
        } = ws
            .execute_tool(
                &ToolRequest {
                    name: "get_map_image".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected map image");
        };
        let recent_ids: Vec<&str> = map_after["space"]["recent_views"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["view_id"].as_str())
            .collect();
        assert!(
            !recent_ids.contains(&v1_id.as_str()),
            "N2: pre-reset view {v1_id} must not appear in current space.recent_views: {recent_ids:?}"
        );

        // N5: Simulated console override TTL expiry, persistent ttl_s=0, partial update, & vitals.
        let Outcome::Tool(c1) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"mood": "happy", "pill": "hi", "ttl_s": 0.02}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(c1["override"]["pill"], "HI");
        let Outcome::Tool(v_active) = ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(v_active["console"]["override"]["mood"], "happy");

        tokio::time::sleep(Duration::from_millis(45)).await;
        let Outcome::Tool(c_after_exp) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"bl": 60}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert!(
            c_after_exp.get("override").is_none(),
            "N5: expired simulated override must disappear on subsequent set_console: {c_after_exp}"
        );
        let Outcome::Tool(v_exp) = ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert!(
            v_exp["console"].get("override").is_none(),
            "N5: expired simulated override must disappear in get_vitals"
        );

        // Persistent ttl_s=0 override survives partial updates until clear=true.
        let _ = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"mood": "thinking", "ttl_s": 0.0}),
                },
                deadline,
                cancel.clone(),
            )
            .await;
        let Outcome::Tool(c_part) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"thought": "Still thinking", "ttl_s": 0.0}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(c_part["override"]["mood"], "thinking");
        assert_eq!(c_part["override"]["txt"], "Still thinking");

        let Outcome::Tool(c_clear) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"clear": true}),
                },
                deadline,
                cancel,
            )
            .await
        else {
            panic!();
        };
        assert_eq!(c_clear["cleared"], true);
        assert!(c_clear.get("override").is_none());

        // N3: fit_vitals_to_budget trims older recent_steps before dropping console recent_events!
        let raw_f = [[300u16; 8]; 8];
        let raw_r = [[250u16; 8]; 8];
        let mut big = json!({
            "ok": true,
            "recent_steps": (1..=6).map(|i| json!({
                "step_id": i,
                "move_spec": format!("waypoint:+0.{i}0,+0.25"),
                "stop_reason": "target_reached",
                "travel_cm": 25.0,
                "start_pose": {"x_m": 0.1, "y_m": 0.2, "heading_deg": 0.0},
                "end_pose": {"x_m": 0.3, "y_m": 0.4, "heading_deg": 10.0},
                "veto_detail": "x".repeat(950)
            })).collect::<Vec<_>>(),
            "console": {
                "connected": true,
                "lift_latched": false,
                "recent_events": [
                    {"seq": 2, "kind": "action", "act": "pet", "accepted": true},
                    {"seq": 1, "kind": "bump", "dir": "front", "mg": 520}
                ]
            },
            "front_terrain": {"ok": true, "raw_mm": raw_f},
            "rear_terrain": {"ok": true, "raw_mm": raw_r}
        });
        assert!(encoded_vitals_tool_message_bytes(&big) > MAX_VITALS_TOOL_MSG_BYTES);
        fit_vitals_to_budget(&mut big);
        assert!(encoded_vitals_tool_message_bytes(&big) <= MAX_VITALS_TOOL_MSG_BYTES);
        assert_eq!(
            big["console"]["recent_events"][0]["act"], "pet",
            "N3: recent pet/bump events must survive when trimming older recent_steps frees budget"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn console_canvas_sketch_upload_expiry_clear_and_compact_telemetry() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-console-canvas-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let scratch = crate::scratchpad::Scratchpad::open(
            crate::scratchpad::ScratchpadConfig::new(dir.join("scratch"), None),
        )
        .unwrap();

        // Write a tiny 32x16 multi-color PNG sketch into /scratch.
        let mut rgb = vec![0u8; 32 * 16 * 3];
        for y in 0..16 {
            for x in 0..32 {
                let c = if x < 16 {
                    [240u8, 60, 40]
                } else {
                    [40u8, 210, 120]
                };
                let o = (y * 32 + x) * 3;
                rgb[o..o + 3].copy_from_slice(&c);
            }
        }
        let mut png = Vec::new();
        {
            use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
            PngEncoder::new(std::io::Cursor::new(&mut png))
                .write_image(&rgb, 32, 16, ColorType::Rgb8.into())
                .unwrap();
        }
        fs::write(scratch.work_dir().join("arena_sketch.png"), &png).unwrap();

        let mut ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig::default()),
            true,
            dir.join("notes.md"),
        )
        .unwrap()
        .with_scratchpad(Some(scratch));
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        // Upload sketch to console canvas with custom title/subtitle and short TTL.
        let Outcome::Tool(res) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({
                        "image_file": "arena_sketch.png",
                        "title": "ARENA SKETCH",
                        "subtitle": "FRONT CORNER",
                        "ttl_s": 0.03
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected Tool outcome");
        };
        assert_eq!(res["ok"], true, "res={res}");
        assert_eq!(res["page"], "canvas");
        assert_eq!(res["canvas_capable"], true);
        assert_eq!(res["canvas"]["title"], "ARENA SKETCH");
        assert_eq!(res["canvas"]["subtitle"], "FRONT CORNER");
        assert_eq!(res["sketch"]["width"], 104);
        assert_eq!(res["sketch"]["height"], 104);
        let preview_sha = res["canvas_preview_sha256"].as_str().unwrap();
        assert!(
            dir.join("tool-images")
                .join(format!("{preview_sha}.png"))
                .exists()
        );

        // Vitals exposes canvas_capable + active canvas summary while alive.
        let Outcome::Tool(v1) = ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(v1["console"]["canvas_capable"], true);
        assert_eq!(v1["console"]["canvas"]["title"], "ARENA SKETCH");

        // After TTL expires, canvas disappears from vitals AND page resets to face (N5).
        tokio::time::sleep(Duration::from_millis(50)).await;
        let Outcome::Tool(v_exp) = ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert!(v_exp["console"].get("canvas").is_none());
        assert_eq!(v_exp["console"]["page"], "face");

        // Persistent upload gets incremented ID=2; navigating to radar sets canvas.show=false (N5).
        let Outcome::Tool(res2) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"image_file": "arena_sketch.png", "ttl_s": 0.0}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(res2["ok"], true);
        assert_eq!(res2["page"], "canvas");
        assert_eq!(res2["canvas"]["id"], 2);
        assert_eq!(res2["canvas"]["show"], true);

        let Outcome::Tool(res_radar) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"page": "radar"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(res_radar["page"], "radar");
        assert_eq!(res_radar["canvas"]["show"], false);

        // Return to canvas page, then verify clear_canvas resets page to face.
        let _ = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"page": "canvas"}),
                },
                deadline,
                cancel.clone(),
            )
            .await;

        let Outcome::Tool(res_clr) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"clear_canvas": true}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(res_clr["ok"], true);
        assert_eq!(res_clr["canvas_cleared"], true);
        assert_eq!(res_clr["page"], "face");
        assert!(res_clr.get("canvas").is_none());

        // Reject orphan title without image_file and combining image_file + clear_canvas.
        let Outcome::Tool(bad_orphan) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"title": "NO IMAGE"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!();
        };
        assert_eq!(bad_orphan["ok"], false);

        let Outcome::Tool(bad_combo) = ws
            .execute_tool(
                &ToolRequest {
                    name: "set_console".into(),
                    arguments: json!({"image_file": "arena_sketch.png", "clear_canvas": true}),
                },
                deadline,
                cancel,
            )
            .await
        else {
            panic!();
        };
        assert_eq!(bad_combo["ok"], false);

        // Live compact_console_telemetry preserves canvas_capable and compact canvas fields.
        let status = json!({
            "console": {
                "connected": true,
                "session_ready": true,
                "canvas_capable": true,
                "page": "canvas",
                "canvas": {
                    "id": 7,
                    "title": "GOTO SEG 1/2",
                    "subtitle": "0.45M REMAINING",
                    "source": "activity",
                    "show": true,
                    "expires_in_s": 28.4,
                    "ack_ok": true,
                    "extra_ignored": "drop_me"
                }
            }
        });
        let compact = compact_console_telemetry(&status).unwrap();
        assert_eq!(compact["canvas_capable"], true);
        assert_eq!(compact["canvas"]["id"], 7);
        assert_eq!(compact["canvas"]["ack_ok"], true);
        assert!(compact["canvas"].get("extra_ignored").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invalid_console_image_file_rejects_whole_batch_before_wheel_step() {
        // B2: Real chat harness batch containing invalid set_console(image_file="/scratch/room.png")
        // alongside a valid 30 deg pivot MUST reject the entire batch at admission with 0 steps!
        use playtime_core::{CommonLimits, RunMode, Sha256Digest, StopReason};
        use playtime_engine::{
            ModelResponse, ToolPolicy,
            chat::ConversationConfig,
            compaction::CompactionSettings,
            execution::{ExecutionConfig, ToolProfile},
        };
        use playtime_harness::Session;
        use std::collections::VecDeque;

        let dir = std::env::temp_dir().join(format!(
            "playtime-mouse-b2-batch-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let ws = Arc::new(Mutex::new(
            MouseWorkspace::open(
                MouseTarget::Simulated(SimMouseConfig {
                    charging: false,
                    tether_state: "disconnected".into(),
                    ..Default::default()
                }),
                true,
                dir.join("notes.md"),
            )
            .unwrap(),
        ));
        let config = ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("1".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.mouse_instructions(),
            inventory: ws.lock().await.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::MouseV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 7,
                limits: CommonLimits {
                    wall_seconds: 60.try_into().unwrap(),
                    generated_tokens: 4096.try_into().unwrap(),
                    tokens_per_call: 1024.try_into().unwrap(),
                    context_tokens: 65536.try_into().unwrap(),
                    model_seconds: 30.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 16384.try_into().unwrap(),
                    log_bytes: (4 * 1024 * 1024).try_into().unwrap(),
                },
                workshop: None,
                scratchpad: false,
            },
            compaction: CompactionSettings {
                allow_finish_run: false,
                summary_tokens: 1024.try_into().unwrap(),
                ..Default::default()
            },
        };
        let session = Session::create(&dir.join("session"), config).unwrap();
        let effects = Arc::new(Mutex::new(MouseEffects {
            inner: ScriptedModel {
                replies: VecDeque::from([
                    ModelResponse {
                        message: json!({
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {"function": {"name": "step", "arguments": {"kind": "pivot", "angle_deg": 30.0}}},
                                {"function": {"name": "set_console", "arguments": {"image_file": "/scratch/room.png"}}}
                            ]
                        }),
                        done: true,
                        generated_tokens: Some(30),
                        prompt_tokens: Some(2000),
                    },
                    ModelResponse {
                        message: json!({"role": "assistant", "content": "Stopped cleanly."}),
                        done: true,
                        generated_tokens: Some(12),
                        prompt_tokens: Some(2200),
                    },
                ]),
                seen_requests: Vec::new(),
            },
            workspace: ws.clone(),
        }));
        let (tx, _rx) = crate::runtime::events();
        let done = crate::runtime::run_turn(
            session,
            "Show sketch and turn.".into(),
            effects,
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(done.result.reason, StopReason::AgentFinished);
        assert_eq!(
            ws.lock().await.sim.as_ref().unwrap().steps_executed,
            0,
            "B2: invalid image_file in mixed batch must reject whole batch before executing pivot"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn look_arena_supports_bridge_downscaling_gating_and_helper_snap() {
        // 1. ArenaCameraSource::parse enforces loopback-only bridge URLs and parses off/auto/cmd.
        assert_eq!(
            ArenaCameraSource::parse("off").unwrap(),
            ArenaCameraSource::Disabled
        );
        assert_eq!(
            ArenaCameraSource::parse("auto").unwrap(),
            ArenaCameraSource::Auto
        );
        assert_eq!(
            ArenaCameraSource::parse("http://127.0.0.1:41234/arena.jpg").unwrap(),
            ArenaCameraSource::BridgeUrl("http://127.0.0.1:41234".into())
        );
        assert!(ArenaCameraSource::parse("http://192.168.1.50:7421").is_err());
        assert!(ArenaCameraSource::parse("https://127.0.0.1:41234").is_err());

        // N1: Direct BridgeUrl construction with non-loopback host MUST also be rejected.
        let dir = std::env::temp_dir().join(format!(
            "playtime-look-arena-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let notes = dir.join("mouse-notes.md");
        assert!(
            MouseWorkspace::open(
                MouseTarget::Simulated(SimMouseConfig::default()),
                false,
                notes.clone(),
            )
            .unwrap()
            .with_arena_camera(ArenaCameraSource::BridgeUrl(
                "http://192.0.2.1:41234".into()
            ))
            .is_err(),
            "N1: direct non-loopback BridgeUrl must fail validation"
        );

        // N2: Corrupt 200-byte JPEG prefix MUST fail decode; oversized (>1 MiB) valid 1280x720
        // JPEG MUST recompress under MAX_IMAGE_BYTES.
        let mut oversized_1280 = Vec::new();
        {
            let mut seed: u32 = 0x1234_5678;
            let img = image::RgbImage::from_fn(1280, 720, |_, _| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let r = (seed >> 24) as u8;
                let g = (seed >> 16) as u8;
                let b = (seed >> 8) as u8;
                image::Rgb([r, g, b])
            });
            let mut enc =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut oversized_1280, 100);
            enc.encode(img.as_raw(), 1280, 720, image::ExtendedColorType::Rgb8)
                .unwrap();
        }
        assert!(
            oversized_1280.len() > playtime_engine::media::MAX_IMAGE_BYTES,
            "fixture must exceed 1 MiB to test N2 recompression (got {} bytes)",
            oversized_1280.len()
        );
        assert!(
            prepare_arena_jpeg(oversized_1280[..200].to_vec()).is_err(),
            "N2: truncated/corrupt JPEG prefix must be rejected"
        );
        let (recomp, rw, rh) = prepare_arena_jpeg(oversized_1280).unwrap();
        assert!(
            recomp.len() <= playtime_engine::media::MAX_IMAGE_BYTES,
            "N2: recompressed JPEG must fit MAX_IMAGE_BYTES, got {}",
            recomp.len()
        );
        assert!(rw <= ARENA_MAX_DIM_PX && rh <= ARENA_MAX_DIM_PX);

        // Build a large synthetic 1600x900 JPEG to verify downscaling to <= 1280px.
        let mut big_jpg = Vec::new();
        {
            let img = image::RgbImage::from_fn(1600, 900, |x, y| {
                image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
            });
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut big_jpg, 80);
            enc.encode(img.as_raw(), 1600, 900, image::ExtendedColorType::Rgb8)
                .unwrap();
        }

        // 2. Disabled source reports arena_camera_available=false and rejects look_arena cleanly.
        let mut disabled_ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig::default()),
            false,
            notes.clone(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let vitals_off = disabled_ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                CancellationToken::new(),
            )
            .await;
        match vitals_off {
            Outcome::Tool(v) => assert_eq!(v["arena_camera_available"], json!(false)),
            other => panic!("expected Tool outcome, got {other:?}"),
        }
        let call_off = disabled_ws
            .execute_tool(
                &ToolRequest {
                    name: "look_arena".into(),
                    arguments: json!({}),
                },
                deadline,
                CancellationToken::new(),
            )
            .await;
        match call_off {
            Outcome::Tool(v) => {
                assert_eq!(v["ok"], json!(false));
                assert_eq!(v["reason"], json!("arena_camera_disabled"));
            }
            other => panic!("expected Tool outcome, got {other:?}"),
        }

        // 3. Loopback HTTP bridge: serves /status and /arena.jpg?fresh=1, flips enabled dynamically.
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let enabled = Arc::new(AtomicBool::new(true));
        let enabled_srv = Arc::clone(&enabled);
        let jpg_srv = big_jpg.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let is_enabled = enabled_srv.load(Ordering::SeqCst);
                if req.starts_with("GET /status ") {
                    let body = json!({
                        "available": true,
                        "enabled": is_enabled,
                        "streaming": true,
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /arena.jpg") {
                    if is_enabled {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            jpg_srv.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&jpg_srv);
                    } else {
                        let body = json!({"error": "disabled by desktop toggle"}).to_string();
                        let resp = format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
            }
        });

        let mut bridge_ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig::default()),
            false,
            notes.clone(),
        )
        .unwrap()
        .with_arena_camera(ArenaCameraSource::BridgeUrl(format!("http://{addr}")))
        .unwrap();

        let vitals_on = bridge_ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                CancellationToken::new(),
            )
            .await;
        match vitals_on {
            Outcome::Tool(v) => assert_eq!(v["arena_camera_available"], json!(true)),
            other => panic!("expected Tool outcome, got {other:?}"),
        }

        let got = bridge_ws
            .execute_tool(
                &ToolRequest {
                    name: "look_arena".into(),
                    arguments: json!({}),
                },
                deadline,
                CancellationToken::new(),
            )
            .await;
        match got {
            Outcome::ToolWithImages { result, images } => {
                assert_eq!(result["ok"], json!(true));
                assert_eq!(result["source"], json!("arena_camera"));
                assert_eq!(result["external_view"], json!(true));
                assert_eq!(result["width"], json!(1280));
                assert_eq!(result["height"], json!(720));
                assert_eq!(images.len(), 1);
                let sha = result["sha256"].as_str().unwrap();
                assert!(dir.join("tool-images").join(format!("{sha}.jpg")).is_file());
                // N3: Overhead arena views must never appear as directional map sightlines.
                assert!(
                    bridge_ws.views.map_sightlines(16).is_empty(),
                    "N3: external overhead views must be excluded from directional map_sightlines"
                );
            }
            other => panic!("expected ToolWithImages, got {other:?}"),
        }

        // Flip permission OFF mid-session: get_vitals immediately reports false and look_arena returns disabled.
        enabled.store(false, Ordering::SeqCst);
        let vitals_toggled = bridge_ws
            .execute_tool(
                &ToolRequest {
                    name: "get_vitals".into(),
                    arguments: json!({}),
                },
                deadline,
                CancellationToken::new(),
            )
            .await;
        match vitals_toggled {
            Outcome::Tool(v) => assert_eq!(v["arena_camera_available"], json!(false)),
            other => panic!("expected Tool outcome, got {other:?}"),
        }
        let blocked = bridge_ws
            .execute_tool(
                &ToolRequest {
                    name: "look_arena".into(),
                    arguments: json!({}),
                },
                deadline,
                CancellationToken::new(),
            )
            .await;
        match blocked {
            Outcome::Tool(v) => {
                assert_eq!(v["ok"], json!(false));
                assert_eq!(v["reason"], json!("arena_camera_disabled"));
            }
            other => panic!("expected Tool outcome, got {other:?}"),
        }
        srv.join().unwrap();

        // 4. Explicit helper executable via `--snap <path>` (Unix).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fixture_jpg = dir.join("fixture.jpg");
            fs::write(&fixture_jpg, &big_jpg).unwrap();
            let helper = dir.join("fake-mouse-arena");
            fs::write(
                &helper,
                format!(
                    "#!/bin/sh\n[ \"$1\" = \"--snap\" ] && cp '{}' \"$2\"\n",
                    fixture_jpg.display()
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&helper).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&helper, perms).unwrap();

            let mut cmd_ws = MouseWorkspace::open(
                MouseTarget::Simulated(SimMouseConfig::default()),
                false,
                notes.clone(),
            )
            .unwrap()
            .with_arena_camera(ArenaCameraSource::Command(helper))
            .unwrap();
            let snap_out = cmd_ws
                .execute_tool(
                    &ToolRequest {
                        name: "look_arena".into(),
                        arguments: json!({}),
                    },
                    deadline,
                    CancellationToken::new(),
                )
                .await;
            match snap_out {
                Outcome::ToolWithImages { result, images } => {
                    assert_eq!(result["ok"], json!(true));
                    assert_eq!(result["width"], json!(1280));
                    assert_eq!(result["height"], json!(720));
                    assert_eq!(images.len(), 1);
                }
                other => panic!("expected ToolWithImages from helper, got {other:?}"),
            }

            // B2: Helper with delayed background descendant writer under tight deadline AND
            // cancellation MUST terminate the whole process group and never materialize the file.
            let leaked_path_log = dir.join("outpath.txt");
            let descendant_helper = dir.join("descendant-arena");
            fs::write(
                &descendant_helper,
                format!(
                    "#!/bin/sh\necho \"$2\" > '{}'\n(sleep 0.35; printf done > \"$2\") &\nwait\n",
                    leaked_path_log.display()
                ),
            )
            .unwrap();
            let mut dperms = fs::metadata(&descendant_helper).unwrap().permissions();
            dperms.set_mode(0o755);
            fs::set_permissions(&descendant_helper, dperms).unwrap();

            let mut desc_ws = MouseWorkspace::open(
                MouseTarget::Simulated(SimMouseConfig::default()),
                false,
                notes.clone(),
            )
            .unwrap()
            .with_arena_camera(ArenaCameraSource::Command(descendant_helper))
            .unwrap();

            // 4a. Deadline expiration at 100 ms.
            let _ = desc_ws
                .execute_tool(
                    &ToolRequest {
                        name: "look_arena".into(),
                        arguments: json!({}),
                    },
                    Instant::now() + Duration::from_millis(100),
                    CancellationToken::new(),
                )
                .await;
            let dl_target = fs::read_to_string(&leaked_path_log)
                .unwrap_or_default()
                .trim()
                .to_owned();
            assert!(
                desc_ws
                    .cleanup(Instant::now() + Duration::from_secs(2))
                    .await
                    .is_empty()
            );
            tokio::time::sleep(Duration::from_millis(450)).await;
            if !dl_target.is_empty() {
                assert!(
                    !Path::new(&dl_target).exists(),
                    "B2: delayed descendant must not create snapshot after deadline: {dl_target}"
                );
            }

            // 4b. Cancellation at 100 ms.
            let _ = fs::remove_file(&leaked_path_log);
            let cancel_tok = CancellationToken::new();
            let cancel_trigger = cancel_tok.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancel_trigger.cancel();
            });
            let _ = desc_ws
                .execute_tool(
                    &ToolRequest {
                        name: "look_arena".into(),
                        arguments: json!({}),
                    },
                    Instant::now() + Duration::from_secs(5),
                    cancel_tok,
                )
                .await;
            let cancel_target = fs::read_to_string(&leaked_path_log)
                .unwrap_or_default()
                .trim()
                .to_owned();
            assert!(
                desc_ws
                    .cleanup(Instant::now() + Duration::from_secs(2))
                    .await
                    .is_empty()
            );
            tokio::time::sleep(Duration::from_millis(450)).await;
            if !cancel_target.is_empty() {
                assert!(
                    !Path::new(&cancel_target).exists(),
                    "B2: delayed descendant must not create snapshot after cancel: {cancel_target}"
                );
            }
        }

        // B3: Delayed HTTP 403 error body cancelled at 75 ms must return promptly (< 300 ms).
        let slow_err_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_err_addr = slow_err_listener.local_addr().unwrap();
        let slow_err_srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = slow_err_listener.accept() {
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 32\r\nConnection: close\r\n\r\n",
                );
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(650));
                let _ = stream.write_all(b"{\"error\":\"delayed 403 payload\"}");
            }
        });
        let mut slow_err_ws = MouseWorkspace::open(
            MouseTarget::Simulated(SimMouseConfig::default()),
            false,
            notes.clone(),
        )
        .unwrap()
        .with_arena_camera(ArenaCameraSource::BridgeUrl(format!(
            "http://{slow_err_addr}"
        )))
        .unwrap();
        let cancel_err = CancellationToken::new();
        let cancel_err_t = cancel_err.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(75)).await;
            cancel_err_t.cancel();
        });
        let t0 = Instant::now();
        let _ = slow_err_ws
            .execute_tool(
                &ToolRequest {
                    name: "look_arena".into(),
                    arguments: json!({}),
                },
                Instant::now() + Duration::from_secs(5),
                cancel_err,
            )
            .await;
        assert!(
            t0.elapsed() < Duration::from_millis(300),
            "B3: cancelled 403 body read took {:?}",
            t0.elapsed()
        );
        slow_err_srv.join().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
