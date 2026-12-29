//! Prusa CORE One+ operator adapter (`ToolProfile::PmttmV1`) for Playtime's
//! compacting chat harness, backed by the local `pmttmd` HTTP daemon.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use playtime_engine::{Effect, EffectKind, ImageAttachment, Outcome, ToolRequest};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{Result, runtime::Effects};

pub const PROFILE: &str = "pmttm-printer-v1";
const MAX_NOTES_BYTES: usize = 16 * 1024;

pub struct PmttmWorkspace {
    base_url: String,
    http: reqwest::Client,
    allow_print: bool,
    notes_path: PathBuf,
}

impl PmttmWorkspace {
    pub fn open(base_url: String, allow_print: bool, notes_path: PathBuf) -> Result<Self> {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err("pmttm_url cannot be empty".into());
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            base_url,
            http,
            allow_print,
            notes_path,
        })
    }

    pub fn target_label(&self) -> String {
        self.base_url.clone()
    }

    pub fn binding(&self) -> Value {
        json!({
            "profile": PROFILE,
            "pmttm_url": self.base_url,
            "notes_path": self.notes_path.display().to_string(),
        })
    }

    pub fn inventory(&self) -> String {
        let mode = if self.allow_print {
            "print-control armed"
        } else {
            "read-only (print controls require confirmation)"
        };
        format!(
            "Target: Prusa CORE One+ via pmttmd ({})\nAuthority: {}\nNotes: {}",
            self.base_url,
            mode,
            self.notes_path.display()
        )
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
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
            let tmp = dir.join(format!("{sha256}.{ext}.tmp"));
            let dst = dir.join(format!("{sha256}.{ext}"));
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &dst);
            }
        }
    }

    async fn get_json_query(
        &self,
        path: &str,
        query: &[(&str, &str)],
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("tool deadline expired".into());
        }
        let mut req = self.http.get(self.url(path));
        if !query.is_empty() {
            req = req.query(query);
        }
        let fut = req.send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(remaining, fut) => res.map_err(|_| "request timed out")??,
        };
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(format!("pmttmd HTTP {status}: {}", body.trim()).into());
        }
        Ok(serde_json::from_str(&body)?)
    }

    async fn get_json(
        &self,
        path: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        self.get_json_query(path, &[], deadline, cancel).await
    }

    async fn get_bytes(
        &self,
        path: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Vec<u8>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("tool deadline expired".into());
        }
        let fut = self.http.get(self.url(path)).send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(remaining, fut) => res.map_err(|_| "request timed out")??,
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("pmttmd HTTP {status}: {}", body.trim()).into());
        }
        Ok(resp.bytes().await?.to_vec())
    }

    async fn post_json(
        &self,
        path: &str,
        payload: Option<&Value>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("tool deadline expired".into());
        }
        let mut req = self.http.post(self.url(path));
        if let Some(body) = payload {
            req = req.json(body);
        }
        let fut = req.send();
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(remaining, fut) => res.map_err(|_| "request timed out")??,
        };
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(format!("pmttmd HTTP {status}: {}", body.trim()).into());
        }
        if body.trim().is_empty() {
            return Ok(json!({"ok": true}));
        }
        Ok(serde_json::from_str(&body)?)
    }

    pub async fn check_ready(
        &mut self,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<()> {
        let _ = self.get_json("/health", deadline, cancel).await?;
        Ok(())
    }

    pub async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
        Vec::new()
    }

    pub async fn execute_tool(
        &mut self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Outcome {
        if cancel.is_cancelled() || deadline <= Instant::now() {
            return Outcome::Tool(
                json!({"ok": false, "error": "pmttm tool cancelled or deadline expired"}),
            );
        }
        let res = match request.name.as_str() {
            "get_status" => self
                .get_json("/api/v1/status", deadline, cancel)
                .await
                .map(|mut v| {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("ok".into(), json!(true));
                    }
                    Outcome::Tool(v)
                }),
            "look" => self.tool_look(deadline, cancel).await,
            "list_files" => {
                let subpath = request
                    .arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let query: Vec<(&str, &str)> = if subpath.is_empty() {
                    Vec::new()
                } else {
                    vec![("path", subpath)]
                };
                self.get_json_query("/api/v1/files", &query, deadline, cancel)
                    .await
                    .map(|mut v| {
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("ok".into(), json!(true));
                        }
                        Outcome::Tool(v)
                    })
            }
            "list_runs" => {
                let limit = request
                    .arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(15) as usize;
                self.get_json("/api/v1/runs", deadline, cancel)
                    .await
                    .map(|mut v| {
                        if let Some(arr) = v.get_mut("runs").and_then(Value::as_array_mut) {
                            arr.truncate(limit);
                        }
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("ok".into(), json!(true));
                        }
                        Outcome::Tool(v)
                    })
            }
            "get_run" => {
                self.tool_get_run(&request.arguments, deadline, cancel)
                    .await
            }
            "add_run_note" => {
                self.tool_add_run_note(&request.arguments, deadline, cancel)
                    .await
            }
            "inspect_bed" => {
                self.tool_inspect_bed(&request.arguments, deadline, cancel)
                    .await
            }
            "start_print" => {
                self.tool_start_print(&request.arguments, deadline, cancel)
                    .await
            }
            "pause_print" => {
                self.tool_job_control(
                    "pause_print",
                    "/api/v1/job/pause",
                    &request.arguments,
                    deadline,
                    cancel,
                )
                .await
            }
            "resume_print" => {
                self.tool_job_control(
                    "resume_print",
                    "/api/v1/job/resume",
                    &request.arguments,
                    deadline,
                    cancel,
                )
                .await
            }
            "stop_print" => {
                self.tool_job_control(
                    "stop_print",
                    "/api/v1/job/stop",
                    &request.arguments,
                    deadline,
                    cancel,
                )
                .await
            }
            "read_notes" => Ok(Outcome::Tool(self.read_notes())),
            "update_notes" => Ok(Outcome::Tool(self.update_notes(&request.arguments))),
            other => Err(format!("unknown pmttm tool: {other}").into()),
        };

        match res {
            Ok(outcome) => outcome,
            Err(err) => Outcome::Tool(json!({"ok": false, "error": err.to_string()})),
        }
    }

    async fn tool_look(&self, deadline: Instant, cancel: CancellationToken) -> Result<Outcome> {
        let jpeg = self
            .get_bytes("/api/v1/camera/snapshot.jpg", deadline, cancel)
            .await?;
        let (w, h) = jpeg_dimensions(&jpeg).unwrap_or((1280, 720));
        let img = ImageAttachment::from_bytes(
            "image/jpeg",
            &jpeg,
            Some(w),
            Some(h),
            Some("Prusa CORE One+ Buddy3D Camera".into()),
        )?;
        self.save_tool_image(&img.sha256, "jpg", &jpeg);
        let result = json!({
            "ok": true,
            "width": w,
            "height": h,
            "bytes": jpeg.len(),
            "sha256": img.sha256,
        });
        Ok(Outcome::ToolWithImages {
            result,
            images: vec![img],
        })
    }

    async fn tool_get_run(
        &self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let run_id = args["run_id"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
            .ok_or("invalid run_id")?;
        let mut detail = self
            .get_json(&format!("/api/v1/runs/{run_id}"), deadline, cancel.clone())
            .await?;

        let frame_name = args["frame_name"].as_str().map(str::to_owned).or_else(|| {
            args["latest_frame"].as_bool().filter(|b| *b).and_then(|_| {
                detail["frames"]
                    .as_array()
                    .and_then(|a| a.last())
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        });

        if let Some(frame) = frame_name {
            if frame.contains('/') || frame.contains("..") {
                return Err("invalid frame_name".into());
            }
            let jpeg = self
                .get_bytes(
                    &format!("/api/v1/runs/{run_id}/frames/{frame}"),
                    deadline,
                    cancel,
                )
                .await?;
            let (w, h) = jpeg_dimensions(&jpeg).unwrap_or((1280, 720));
            let label = format!("Run {run_id} · {frame}");
            let img =
                ImageAttachment::from_bytes("image/jpeg", &jpeg, Some(w), Some(h), Some(label))?;
            self.save_tool_image(&img.sha256, "jpg", &jpeg);
            if let Some(obj) = detail.as_object_mut() {
                obj.insert("ok".into(), json!(true));
                obj.insert("frame_sha256".into(), json!(img.sha256));
                obj.insert("frame_attached".into(), json!(frame));
            }
            return Ok(Outcome::ToolWithImages {
                result: detail,
                images: vec![img],
            });
        }

        if let Some(obj) = detail.as_object_mut() {
            obj.insert("ok".into(), json!(true));
        }
        Ok(Outcome::Tool(detail))
    }

    async fn tool_add_run_note(
        &self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let run_id = args["run_id"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains(".."))
            .ok_or("invalid run_id")?;
        let text = args["text"].as_str().ok_or("missing note text")?;
        let payload = json!({
            "author": "pmttm-chat",
            "text": text,
            "outcome": args.get("outcome").and_then(Value::as_str),
            "rating": args.get("rating").and_then(Value::as_u64),
        });
        let mut updated = self
            .post_json(
                &format!("/api/v1/runs/{run_id}/notes"),
                Some(&payload),
                deadline,
                cancel,
            )
            .await?;
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("ok".into(), json!(true));
        }
        Ok(Outcome::Tool(updated))
    }

    async fn tool_inspect_bed(
        &self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let target_z = match args.get("target_z") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let z = v.as_f64().ok_or("target_z must be a number in 0..=200")?;
                if !z.is_finite() || !(0.0..=200.0).contains(&z) {
                    return Err("target_z must be between 0 and 200 mm".into());
                }
                Some(z)
            }
        };
        if !self.allow_print {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "pending_confirmation": true,
                "reason": "print_control_disabled",
                "action": "inspect_bed",
                "target_z": target_z,
                "rationale": args.get("rationale").and_then(Value::as_str).unwrap_or(""),
                "message": "Print control is in Read-only mode. Prepared a Confirm & Run card for the operator.",
            })));
        }

        // Explicitly arm safety on pmttmd before starting the zero-heat move.
        let _ = self
            .post_json(
                "/api/v1/safety",
                Some(&json!({"armed": true})),
                deadline,
                cancel.clone(),
            )
            .await?;

        let payload = match target_z {
            Some(z) => json!({"target_z": z}),
            None => json!({}),
        };
        let mut res = self
            .post_json(
                "/api/v1/inspect-bed",
                Some(&payload),
                deadline,
                cancel.clone(),
            )
            .await?;

        // Poll briefly until the zero-heat XY park finishes so we can attach a clear snapshot.
        let mut settled = false;
        let poll_end = (Instant::now() + Duration::from_secs(30)).min(deadline);
        for step in 0..30 {
            let now = Instant::now();
            if now >= poll_end || cancel.is_cancelled() {
                break;
            }
            let sleep_for = Duration::from_secs(1).min(poll_end.saturating_duration_since(now));
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(sleep_for) => {}
            }
            if step >= 2
                && let Ok(st) = self
                    .get_json("/api/v1/status", deadline, cancel.clone())
                    .await
            {
                let state = st["printer"]["state"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_uppercase();
                if matches!(state.as_str(), "IDLE" | "FINISHED" | "STOPPED") {
                    settled = true;
                    break;
                }
            }
        }

        if let Some(obj) = res.as_object_mut() {
            obj.insert("settled".into(), json!(settled));
        }

        if !cancel.is_cancelled()
            && Instant::now() < deadline
            && let Ok(jpeg) = self
                .get_bytes("/api/v1/camera/snapshot.jpg", deadline, cancel)
                .await
        {
            let (w, h) = jpeg_dimensions(&jpeg).unwrap_or((1280, 720));
            if let Ok(img) = ImageAttachment::from_bytes(
                "image/jpeg",
                &jpeg,
                Some(w),
                Some(h),
                Some("Prusa CORE One+ Buddy3D Camera (after inspect_bed)".into()),
            ) {
                self.save_tool_image(&img.sha256, "jpg", &jpeg);
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("snapshot_width".into(), json!(w));
                    obj.insert("snapshot_height".into(), json!(h));
                    obj.insert("snapshot_bytes".into(), json!(jpeg.len()));
                    obj.insert("snapshot_sha256".into(), json!(img.sha256));
                }
                return Ok(Outcome::ToolWithImages {
                    result: res,
                    images: vec![img],
                });
            }
        }

        Ok(Outcome::Tool(res))
    }

    async fn tool_start_print(
        &self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let path = args["path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("missing file path")?;
        let bed_clear = args["bed_clear"].as_bool().unwrap_or(false);
        if !bed_clear {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "reason": "bed_clear_required",
                "error": "bed_clear must be true after verifying the build plate is clear with look.",
            })));
        }
        if !self.allow_print {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "pending_confirmation": true,
                "reason": "print_control_disabled",
                "action": "start_print",
                "path": path,
                "bed_clear": true,
                "rationale": args.get("rationale").and_then(Value::as_str).unwrap_or(""),
                "message": "Print control is in Read-only mode. Prepared a Confirm & Run card for the operator.",
            })));
        }
        // Explicitly arm & confirm bed_clear on pmttmd before starting.
        let _ = self
            .post_json(
                "/api/v1/safety",
                Some(&json!({"armed": true, "bed_clear": true})),
                deadline,
                cancel.clone(),
            )
            .await?;
        let res = self
            .post_json(
                "/api/v1/print/start",
                Some(&json!({"path": path, "bed_clear": true})),
                deadline,
                cancel,
            )
            .await?;
        Ok(Outcome::Tool(res))
    }

    async fn tool_job_control(
        &self,
        action: &str,
        endpoint: &str,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        if !self.allow_print {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "pending_confirmation": true,
                "reason": "print_control_disabled",
                "action": action,
                "endpoint": endpoint,
                "rationale": args.get("rationale").and_then(Value::as_str).unwrap_or(""),
                "message": "Print control is in Read-only mode. Prepared a Confirm & Run card for the operator.",
            })));
        }
        if action == "resume_print" {
            let _ = self
                .post_json(
                    "/api/v1/safety",
                    Some(&json!({"armed": true})),
                    deadline,
                    cancel.clone(),
                )
                .await?;
        }
        let res = self.post_json(endpoint, None, deadline, cancel).await?;
        Ok(Outcome::Tool(res))
    }

    fn read_notes(&self) -> Value {
        let content = fs::read_to_string(&self.notes_path).unwrap_or_default();
        json!({
            "ok": true,
            "path": self.notes_path.display().to_string(),
            "bytes": content.len(),
            "content": content,
        })
    }

    fn update_notes(&self, args: &Value) -> Value {
        let Some(content) = args["content"].as_str() else {
            return json!({"ok": false, "error": "missing content"});
        };
        if content.len() > MAX_NOTES_BYTES {
            return json!({"ok": false, "error": "notes exceed 16 KiB limit"});
        }
        if let Some(parent) = self.notes_path.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            return json!({"ok": false, "error": format!("mkdir failed: {err}")});
        }
        match write_atomic(&self.notes_path, content.as_bytes()) {
            Ok(()) => json!({"ok": true, "bytes_written": content.len()}),
            Err(err) => json!({"ok": false, "error": format!("write failed: {err}")}),
        }
    }
}

pub struct PmttmEffects<M> {
    pub inner: M,
    pub workspace: Arc<Mutex<PmttmWorkspace>>,
}

#[async_trait::async_trait]
impl<M: Effects> Effects for PmttmEffects<M> {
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
                    Err(error) => Outcome::Failed(format!("pmttmd unreachable: {error}")),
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

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

/// Extract `(width, height)` from a JPEG SOF0/SOF1/SOF2 segment.
fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < data.len() {
        while i < data.len() && data[i] != 0xFF {
            i += 1;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        if matches!(marker, 0xC0..=0xC3) && seg_len >= 7 {
            let height = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let width = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            return Some((width, height));
        }
        i += seg_len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn start_print_returns_pending_confirmation_when_read_only() {
        let tmp = std::env::temp_dir().join("pmttm-ws-test-notes.md");
        let mut ws = PmttmWorkspace::open("http://127.0.0.1:7431".into(), false, tmp).unwrap();
        let out = ws
            .execute_tool(
                &ToolRequest {
                    name: "start_print".into(),
                    arguments: json!({"path": "SPATUL~1.BGC", "bed_clear": true}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(val) = out else {
            panic!("expected Outcome::Tool");
        };
        assert_eq!(val["pending_confirmation"], true);
        assert_eq!(val["reason"], "print_control_disabled");
    }

    #[tokio::test]
    async fn inspect_bed_returns_pending_confirmation_when_read_only() {
        let tmp = std::env::temp_dir().join("pmttm-ws-test-inspect-notes.md");
        let mut ws = PmttmWorkspace::open("http://127.0.0.1:7431".into(), false, tmp).unwrap();
        let out = ws
            .execute_tool(
                &ToolRequest {
                    name: "inspect_bed".into(),
                    arguments: json!({"target_z": 120.0, "rationale": "Clear gantry to view bed"}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(val) = out else {
            panic!("expected Outcome::Tool");
        };
        assert_eq!(val["pending_confirmation"], true);
        assert_eq!(val["reason"], "print_control_disabled");
        assert_eq!(val["action"], "inspect_bed");
        assert_eq!(val["target_z"], 120.0);
    }

    #[tokio::test]
    async fn inspect_bed_rejects_out_of_range_target_z() {
        let tmp = std::env::temp_dir().join("pmttm-ws-test-inspect-err-notes.md");
        let mut ws = PmttmWorkspace::open("http://127.0.0.1:7431".into(), false, tmp).unwrap();
        let out = ws
            .execute_tool(
                &ToolRequest {
                    name: "inspect_bed".into(),
                    arguments: json!({"target_z": 250.0}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(val) = out else {
            panic!("expected Outcome::Tool");
        };
        assert_eq!(val["ok"], false);
        assert!(val["error"].as_str().unwrap_or("").contains("0 and 200"));
    }
}
