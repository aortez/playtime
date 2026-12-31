//! Devbot Operator Advisor adapter (`ToolProfile::DevbotV1`) for Playtime's
//! compacting chat harness. Supports both live loopback HTTP inspection +
//! frozen preview proposals against `devbot-service` (with a scoped
//! read+preview-only bearer token) and a deterministic in-process simulator
//! (`--devbot-sim`) for offline testing.

use crate::{Result, runtime::Effects};
use playtime_engine::{Effect, EffectKind, Outcome, ToolRequest};
use serde_json::{Map, Value, json};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub const PROFILE: &str = "devbot-v1";
const MAX_TOKEN_BYTES: usize = 256;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum DevbotTarget {
    Live {
        base_url: String,
        instance: String,
        project: String,
        token_file: PathBuf,
    },
    Simulated {
        project: String,
    },
}

#[derive(Clone, Debug)]
struct SimState {
    project: String,
    next_preview: u64,
}

pub struct DevbotWorkspace {
    target: DevbotTarget,
    http: Option<reqwest::Client>,
    sim: Option<SimState>,
    output_bytes: usize,
}

impl DevbotWorkspace {
    pub fn open(target: DevbotTarget, output_bytes: usize) -> Result<Self> {
        let output_bytes = output_bytes.clamp(4096, 128 * 1024);
        let (target, http, sim) = match target {
            DevbotTarget::Live {
                base_url,
                instance,
                project,
                token_file,
            } => {
                let normalized = normalize_devbot_url(&base_url)?;
                validate_uuid_like(&project, "project")?;
                if instance.trim().is_empty() || instance.len() > 128 {
                    return Err("devbot service instance must be non-empty".into());
                }
                // Validate the token file up front so permission or ownership
                // problems fail clearly before inference begins.
                let _ = read_private_token(&token_file)?;
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .http1_only()
                    .connect_timeout(Duration::from_secs(5))
                    .build()?;
                (
                    DevbotTarget::Live {
                        base_url: normalized,
                        instance,
                        project,
                        token_file,
                    },
                    Some(client),
                    None,
                )
            }
            DevbotTarget::Simulated { project } => {
                validate_uuid_like(&project, "project")?;
                let state = SimState {
                    project: project.clone(),
                    next_preview: 1,
                };
                (DevbotTarget::Simulated { project }, None, Some(state))
            }
        };
        Ok(Self {
            target,
            http,
            sim,
            output_bytes,
        })
    }

    pub fn project_id(&self) -> &str {
        match &self.target {
            DevbotTarget::Live { project, .. } | DevbotTarget::Simulated { project } => project,
        }
    }

    /// Deliberately excludes ephemeral service port, instance ID, and bearer
    /// token so saved conversations resume cleanly across `devbot-service`
    /// restarts while staying bound strictly to this project.
    pub fn binding(&self) -> Value {
        let mode = match &self.target {
            DevbotTarget::Live { .. } => "live",
            DevbotTarget::Simulated { .. } => "simulated",
        };
        json!({
            "profile": PROFILE,
            "project": self.project_id(),
            "mode": mode,
        })
    }

    pub fn inventory(&self) -> String {
        match &self.target {
            DevbotTarget::Live { project, .. } => format!(
                "Devbot Operator Advisor for project {project} (read-only inspection + frozen preview proposals; operator confirmation required for all actions)."
            ),
            DevbotTarget::Simulated { project } => format!(
                "Simulated Devbot Operator Advisor for project {project} (read-only inspection + frozen preview proposals)."
            ),
        }
    }

    pub fn target_label(&self) -> String {
        match &self.target {
            DevbotTarget::Live { project, .. } => format!("devbot ({project})"),
            DevbotTarget::Simulated { project } => format!("devbot-sim ({project})"),
        }
    }

    async fn check_ready(&self, deadline: Instant, cancel: CancellationToken) -> Result<()> {
        match &self.target {
            DevbotTarget::Live { .. } => {
                let (status, _) = self
                    .live_request("GET", "/v1/status", None, deadline, cancel)
                    .await?;
                if status != 200 {
                    return Err(format!("GET /v1/status returned HTTP {status}").into());
                }
                Ok(())
            }
            DevbotTarget::Simulated { .. } => Ok(()),
        }
    }

    async fn live_request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<(u16, Value)> {
        let DevbotTarget::Live {
            base_url,
            instance,
            token_file,
            ..
        } = &self.target
        else {
            return Err("live_request called in simulated mode".into());
        };
        let token = read_private_token(token_file)?;
        let client = self.http.as_ref().ok_or("missing HTTP client")?;
        let url = format!("{base_url}{path}");
        let expected_instance = instance.clone();
        let fut = async move {
            let mut req = match method {
                "GET" => client.get(&url),
                "POST" => client.post(&url),
                other => return Err(format!("unsupported HTTP method {other}").into()),
            };
            req = req
                .header("Authorization", format!("Bearer {token}"))
                .header("X-Devbot-Service-Instance", &expected_instance);
            if let Some(payload) = body {
                req = req
                    .header("Content-Type", "application/json")
                    .body(serde_json::to_vec(payload)?);
            }
            let mut resp = req.send().await?;
            let resp_instance = resp
                .headers()
                .get("X-Devbot-Service-Instance")
                .and_then(|v| v.to_str().ok());
            if resp_instance != Some(expected_instance.as_str()) {
                return Err("devbot-service instance header mismatch".into());
            }
            let status = resp.status().as_u16();
            let mut raw = Vec::new();
            while let Some(chunk) = resp.chunk().await? {
                if raw.len().saturating_add(chunk.len()) > MAX_HTTP_BODY_BYTES {
                    return Err("devbot-service response exceeded 4 MiB limit".into());
                }
                raw.extend_from_slice(&chunk);
            }
            let parsed = serde_json::from_slice::<Value>(&raw)
                .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&raw).into_owned()}));
            Ok::<(u16, Value), crate::Error>((status, parsed))
        };
        bounded(deadline, &cancel, fut).await
    }

    pub async fn execute_tool(
        &mut self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Outcome {
        let result = match &self.target {
            DevbotTarget::Live { .. } => self.execute_live(request, deadline, cancel).await,
            DevbotTarget::Simulated { .. } => self.execute_sim(request),
        };
        match result {
            Ok(value) => Outcome::Tool(cap_tool_value(value, self.output_bytes)),
            Err(error) => Outcome::Tool(json!({"ok": false, "error": error.to_string()})),
        }
    }

    async fn execute_live(
        &self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let project = self.project_id().to_owned();
        let args = &request.arguments;
        match request.name.as_str() {
            "devbot_overview" => {
                let val = self
                    .live_get_ok(
                        &format!("/v1/projects/{project}/overview"),
                        deadline,
                        cancel,
                    )
                    .await?;
                Ok(compact_overview(val))
            }
            "devbot_goals" => {
                let val = self
                    .live_get_ok(&format!("/v1/projects/{project}/goals"), deadline, cancel)
                    .await?;
                if let Some(goal_id) = args
                    .get("goal_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    validate_uuid_like(goal_id, "goal_id")?;
                    return Ok(compact_single_goal_response(&val, goal_id));
                }
                let include_all = args["include_all"].as_bool().unwrap_or(false);
                Ok(compact_goals_list(val, include_all))
            }
            "devbot_appraisals" => {
                let limit = args["limit"].as_u64().unwrap_or(1).clamp(1, 20) as usize;
                let val = self
                    .live_get_ok(
                        &format!("/v1/projects/{project}/appraisals"),
                        deadline,
                        cancel,
                    )
                    .await?;
                Ok(compact_appraisals(val, limit))
            }
            "devbot_findings" => {
                let val = self
                    .live_get_ok(
                        &format!("/v1/projects/{project}/findings"),
                        deadline,
                        cancel,
                    )
                    .await?;
                if let Some(finding_id) = args
                    .get("finding_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    validate_uuid_like(finding_id, "finding_id")?;
                    return Ok(compact_single_finding_response(&val, finding_id));
                }
                let task_filter = match args
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(tid) => {
                        validate_uuid_like(tid, "task_id")?;
                        Some(tid.to_owned())
                    }
                    None => None,
                };
                let limit = args["limit"].as_u64().unwrap_or(6).clamp(1, 50) as usize;
                Ok(compact_findings_list(val, task_filter.as_deref(), limit))
            }
            "devbot_outcomes" => {
                let limit = args["limit"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
                let mut val = self
                    .live_get_ok(
                        &format!("/v1/projects/{project}/outcomes"),
                        deadline,
                        cancel,
                    )
                    .await?;
                trim_newest_first(&mut val, "outcomes", limit);
                Ok(val)
            }
            "devbot_inbox" => {
                self.live_get_ok(&format!("/v1/projects/{project}/inbox"), deadline, cancel)
                    .await
            }
            "devbot_mission" => {
                self.live_get_ok(&format!("/v1/projects/{project}/mission"), deadline, cancel)
                    .await
            }
            "devbot_board" => {
                let limit = args["limit_tasks"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
                let board = match self
                    .live_get_ok(
                        &format!("/v1/projects/{project}/board-summary"),
                        deadline,
                        cancel.clone(),
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(_) => {
                        self.live_get_ok(&format!("/v1/projects/{project}/board"), deadline, cancel)
                            .await?
                    }
                };
                Ok(compact_board(board, limit))
            }
            "devbot_task_detail" => {
                let task_id = args["task_id"].as_str().ok_or("task_id string required")?;
                validate_uuid_like(task_id, "task_id")?;
                let detail = self
                    .live_get_ok(
                        &format!("/v1/projects/{project}/tasks/{task_id}"),
                        deadline,
                        cancel.clone(),
                    )
                    .await?;
                let mut out = Map::new();
                out.insert("task".into(), compact_task_detail(detail));
                if args["include_timeline"].as_bool().unwrap_or(false) {
                    let timeline = self
                        .live_get_optional(
                            &format!("/v1/projects/{project}/tasks/{task_id}/timeline"),
                            deadline,
                            cancel.clone(),
                        )
                        .await;
                    out.insert("timeline".into(), timeline);
                }
                if args["include_digest"].as_bool().unwrap_or(false) {
                    let digest = self
                        .live_get_optional(
                            &format!("/v1/projects/{project}/tasks/{task_id}/digest"),
                            deadline,
                            cancel.clone(),
                        )
                        .await;
                    out.insert("digest".into(), digest);
                }
                if args["include_evidence"].as_bool().unwrap_or(false) {
                    let evidence = self
                        .live_get_optional(
                            &format!("/v1/projects/{project}/tasks/{task_id}/evidence"),
                            deadline,
                            cancel.clone(),
                        )
                        .await;
                    out.insert("evidence".into(), evidence);
                }
                if args["include_patch"].as_bool().unwrap_or(false) {
                    let patch = self
                        .live_get_optional(
                            &format!("/v1/projects/{project}/tasks/{task_id}/patch"),
                            deadline,
                            cancel,
                        )
                        .await;
                    out.insert("patch".into(), patch);
                }
                Ok(Value::Object(out))
            }
            "devbot_read_file" => {
                let path = args["path"].as_str().ok_or("path string required")?;
                let mut payload = json!({"path": path});
                if let Some(start) = args["start_line"].as_u64() {
                    payload["start_line"] = json!(start);
                }
                if let Some(end) = args["end_line"].as_u64() {
                    payload["end_line"] = json!(end);
                }
                let (status, body) = self
                    .live_request(
                        "POST",
                        &format!("/v1/projects/{project}/read-file"),
                        Some(&payload),
                        deadline,
                        cancel,
                    )
                    .await?;
                if matches!(status, 200 | 202) {
                    Ok(body)
                } else {
                    Ok(json!({
                        "ok": false,
                        "status": status,
                        "error": body["error"].as_str().unwrap_or("read-file failed"),
                    }))
                }
            }
            "devbot_search_files" => {
                let mut payload = Map::new();
                if let Some(q) = args["query"].as_str() {
                    payload.insert("query".into(), json!(q));
                }
                if let Some(p) = args["path_prefix"].as_str() {
                    payload.insert("path_prefix".into(), json!(p));
                }
                if let Some(c) = args["path_contains"].as_str() {
                    payload.insert("path_contains".into(), json!(c));
                }
                if let Some(m) = args["max_matches"].as_u64() {
                    payload.insert("max_matches".into(), json!(m));
                }
                let body_val = Value::Object(payload);
                let (status, body) = self
                    .live_request(
                        "POST",
                        &format!("/v1/projects/{project}/search-files"),
                        Some(&body_val),
                        deadline,
                        cancel,
                    )
                    .await?;
                if matches!(status, 200 | 202) {
                    Ok(body)
                } else {
                    Ok(json!({
                        "ok": false,
                        "status": status,
                        "error": body["error"].as_str().unwrap_or("search-files failed"),
                    }))
                }
            }
            "devbot_propose_action" => {
                let action = args["action"].as_str().ok_or("action string required")?;
                let rationale = args["rationale"]
                    .as_str()
                    .ok_or("rationale string required")?
                    .trim();
                if rationale.is_empty() || rationale.len() > 2000 {
                    return Err("rationale must be non-empty and at most 2000 bytes".into());
                }
                let task_value = match args.get("task_id").and_then(Value::as_str) {
                    Some(tid) if !tid.trim().is_empty() => {
                        validate_uuid_like(tid, "task_id")?;
                        json!(tid)
                    }
                    _ => Value::Null,
                };
                let input = args
                    .get("input")
                    .and_then(Value::as_object)
                    .ok_or("input must be a JSON object")?;
                let payload = json!({
                    "project": project,
                    "task": task_value,
                    "action": action,
                    "input": input,
                });
                let (status, body) = self
                    .live_request("POST", "/v1/previews", Some(&payload), deadline, cancel)
                    .await?;
                if !matches!(status, 200 | 202) {
                    return Ok(json!({
                        "ok": false,
                        "status": status,
                        "error": body["error"].as_str().unwrap_or("preview request rejected"),
                    }));
                }
                let preview_id = body["id"]
                    .as_str()
                    .ok_or("devbot-service preview missing id")?;
                Ok(json!({
                    "ok": true,
                    "proposal": {
                        "preview_id": preview_id,
                        "project": body["project"],
                        "task": body["task"],
                        "action": body["action"],
                        "label": body["label"],
                        "effects": body["effects"],
                        "input": body["input"],
                        "rationale": rationale,
                        "status": "pending_operator_confirmation"
                    }
                }))
            }
            other => Err(format!("unknown devbot tool: {other}").into()),
        }
    }

    async fn live_get_ok(
        &self,
        path: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let (status, body) = self
            .live_request("GET", path, None, deadline, cancel)
            .await?;
        if status == 200 {
            Ok(body)
        } else {
            Ok(json!({
                "ok": false,
                "status": status,
                "error": body["error"].as_str().unwrap_or("request failed"),
            }))
        }
    }

    async fn live_get_optional(
        &self,
        path: &str,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Value {
        match self.live_request("GET", path, None, deadline, cancel).await {
            Ok((200, body)) => body,
            Ok((status, body)) => json!({
                "unavailable": true,
                "status": status,
                "error": body["error"].as_str().unwrap_or("unavailable"),
            }),
            Err(error) => json!({"unavailable": true, "error": error.to_string()}),
        }
    }

    fn execute_sim(&mut self, request: &ToolRequest) -> Result<Value> {
        let sim = self.sim.as_mut().ok_or("missing simulated devbot state")?;
        let args = &request.arguments;
        match request.name.as_str() {
            "devbot_overview" => Ok(json!({
                "project": sim.project,
                "name": "Simulated Project",
                "freshness": "observed",
                "base_commit": "0000000000000000000000000000000000000001",
                "controls_enabled": true,
                "chat_enabled": true,
                "active_goals": [
                    {
                        "id": "11111111-1111-4111-8111-111111111111",
                        "title": "Simulated primary goal",
                        "priority": 1,
                        "status": "active"
                    }
                ],
                "proposed_goals": [
                    {
                        "id": "22222222-2222-4222-8222-222222222222",
                        "title": "Simulated proposed follow-up",
                        "priority": 2,
                        "status": "proposed"
                    }
                ],
                "pending_inbox_notes": 0,
                "findings_count": 1,
                "frontier": {"present": false},
                "recent_actions": []
            })),
            "devbot_goals" => {
                let val = json!({
                    "project": sim.project,
                    "goals_digest": "a".repeat(64),
                    "goals": [
                        {
                            "id": "11111111-1111-4111-8111-111111111111",
                            "title": "Simulated primary goal",
                            "priority": 1,
                            "status": "active",
                            "rationale": "Simulated active goal."
                        },
                        {
                            "id": "22222222-2222-4222-8222-222222222222",
                            "title": "Simulated proposed follow-up",
                            "priority": 2,
                            "status": "proposed",
                            "rationale": "Awaiting operator approval."
                        }
                    ]
                });
                if let Some(goal_id) = args
                    .get("goal_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    validate_uuid_like(goal_id, "goal_id")?;
                    Ok(compact_single_goal_response(&val, goal_id))
                } else {
                    let include_all = args["include_all"].as_bool().unwrap_or(false);
                    Ok(compact_goals_list(val, include_all))
                }
            }
            "devbot_appraisals" => Ok(json!({
                "appraisals": [{
                    "id": "33333333-3333-4333-8333-333333333333",
                    "state_summary": "Simulated baseline is healthy.",
                    "verified_capabilities": ["baseline checks pass"],
                    "gaps": ["follow-up goal not yet approved"]
                }]
            })),
            "devbot_findings" => Ok(json!({
                "findings_digest": "b".repeat(64),
                "findings": [{
                    "id": "44444444-4444-4444-8444-444444444444",
                    "title": "Simulated finding",
                    "conclusion": "confirmed",
                    "summary": "Verified in simulation."
                }]
            })),
            "devbot_outcomes" => Ok(json!({"outcomes": []})),
            "devbot_inbox" => Ok(json!({"directives": []})),
            "devbot_mission" => Ok(json!({
                "present": true,
                "path": "docs/mission.md",
                "content": "# Simulated Mission\nKeep checks green and advance goals cleanly.\n"
            })),
            "devbot_board" => Ok(json!({"tasks": [], "frontier": {"present": false}})),
            "devbot_task_detail" => {
                let task_id = args["task_id"].as_str().ok_or("task_id required")?;
                validate_uuid_like(task_id, "task_id")?;
                Ok(json!({"task": {"id": task_id, "status": "simulated"}}))
            }
            "devbot_read_file" => {
                let path = args["path"].as_str().ok_or("path required")?;
                Ok(json!({
                    "path": path,
                    "base_commit": "0000000000000000000000000000000000000001",
                    "start_line": args["start_line"].as_u64().unwrap_or(1),
                    "end_line": args["end_line"].as_u64().unwrap_or(20),
                    "content": format!("# Simulated excerpt of {path}\n")
                }))
            }
            "devbot_search_files" => {
                if let Some(query) = args["query"].as_str() {
                    Ok(json!({
                        "base_commit": "0000000000000000000000000000000000000001",
                        "query": query,
                        "files_scanned": 1,
                        "truncated": false,
                        "matches": [{
                            "path": "docs/mission.md",
                            "line": 1,
                            "text": format!("# Simulated match for {query}")
                        }]
                    }))
                } else {
                    Ok(json!({
                        "base_commit": "0000000000000000000000000000000000000001",
                        "truncated": false,
                        "paths": ["docs/mission.md"]
                    }))
                }
            }
            "devbot_propose_action" => {
                let action = args["action"].as_str().ok_or("action required")?;
                let rationale = args["rationale"].as_str().ok_or("rationale required")?;
                let input = args
                    .get("input")
                    .and_then(Value::as_object)
                    .ok_or("input object required")?;
                let preview_id = format!("99999999-9999-4999-8999-{:012}", sim.next_preview);
                sim.next_preview += 1;
                Ok(json!({
                    "ok": true,
                    "proposal": {
                        "preview_id": preview_id,
                        "project": sim.project,
                        "task": args.get("task_id").cloned().unwrap_or(Value::Null),
                        "action": action,
                        "label": format!("Simulated {action}"),
                        "effects": [format!("Simulated preview for {action}; requires operator confirmation.")],
                        "input": input,
                        "rationale": rationale,
                        "status": "pending_operator_confirmation"
                    }
                }))
            }
            other => Err(format!("unknown devbot tool: {other}").into()),
        }
    }

    pub async fn cleanup(&mut self, _deadline: Instant) -> Vec<String> {
        vec![]
    }
}

pub struct DevbotEffects<M> {
    pub inner: M,
    pub workspace: Arc<Mutex<DevbotWorkspace>>,
}

#[async_trait::async_trait]
impl<M: Effects> Effects for DevbotEffects<M> {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome {
        match &effect.kind {
            EffectKind::StartWorkspace => {
                let ws = self.workspace.lock().await;
                match ws.check_ready(deadline, cancel).await {
                    Ok(()) => Outcome::WorkspaceStarted,
                    Err(error) => Outcome::Failed(format!("devbot service unreachable: {error}")),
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

fn normalize_devbot_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let Some(port_str) = trimmed.strip_prefix("http://127.0.0.1:") else {
        return Err("devbot URL must be a loopback http://127.0.0.1:<port> address".into());
    };
    let port: u16 = port_str
        .parse()
        .map_err(|_| "devbot URL must have a valid numeric loopback port")?;
    if port == 0 {
        return Err("devbot URL port must be non-zero".into());
    }
    Ok(format!("http://127.0.0.1:{port}"))
}

fn validate_uuid_like(value: &str, label: &str) -> Result<()> {
    let bytes = value.as_bytes();
    let ok = bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    if !ok {
        return Err(format!("{label} must be a UUID").into());
    }
    Ok(())
}

fn read_private_token(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    let uid = fs::metadata("/proc/self")?.uid();
    if !meta.file_type().is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(
            "devbot token file must be a regular file owned by you with 0600 permissions".into(),
        );
    }
    if meta.len() as usize > MAX_TOKEN_BYTES {
        return Err("devbot token file exceeds 256 bytes".into());
    }
    let token = fs::read_to_string(path)?.trim().to_owned();
    if token.is_empty() || token.contains(['\r', '\n', ' ']) {
        return Err("devbot token file must contain a single non-empty token".into());
    }
    Ok(token)
}

/// Keep the newest `limit` entries and order them newest-first so the most
/// recent findings, outcomes, and appraisals always appear before any output
/// byte truncation.
fn trim_newest_first(value: &mut Value, key: &str, limit: usize) {
    let mut omitted = 0usize;
    let mut trimmed = false;
    if let Some(arr) = value.get_mut(key).and_then(Value::as_array_mut) {
        if arr.len() > limit {
            omitted = arr.len() - limit;
            arr.drain(0..omitted);
        }
        arr.reverse();
        trimmed = true;
    }
    if trimmed {
        if omitted > 0 {
            value["omitted_older"] = json!(omitted);
        }
        value["order"] = json!("newest_first");
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        (format!("{kept}..."), true)
    } else {
        (kept, false)
    }
}

fn compact_string_list(items: &[Value], max_items: usize, max_chars: usize) -> (Vec<Value>, usize) {
    let total = items.len();
    let compact = items
        .iter()
        .take(max_items)
        .map(|item| match item.as_str() {
            Some(s) => Value::String(truncate_chars(s, max_chars).0),
            None => item.clone(),
        })
        .collect();
    (compact, total.saturating_sub(max_items))
}

fn compact_goal_result(res: &Value, max_summary_chars: usize) -> Value {
    let Some(obj) = res.as_object() else {
        return res.clone();
    };
    let mut out = Map::new();
    for key in [
        "recorded_at",
        "kind",
        "task",
        "finding_id",
        "commit",
        "progress_id",
    ] {
        if let Some(v) = obj.get(key)
            && !v.is_null()
        {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(summary) = obj.get("summary").and_then(Value::as_str) {
        out.insert(
            "summary".into(),
            Value::String(truncate_chars(summary, max_summary_chars).0),
        );
    }
    Value::Object(out)
}

fn compact_single_goal_response(val: &Value, goal_id: &str) -> Value {
    let Some(goals) = val.get("goals").and_then(Value::as_array) else {
        return val.clone();
    };
    let Some(found) = goals.iter().find(|g| g["id"].as_str() == Some(goal_id)) else {
        return json!({
            "ok": false,
            "error": format!("Goal {goal_id} not found"),
        });
    };
    let mut goal = found.clone();
    if let Some(obj) = goal.as_object_mut()
        && let Some(results) = obj.get("results").and_then(Value::as_array)
    {
        let total = results.len();
        let keep = 12usize;
        let recent: Vec<Value> = results
            .iter()
            .rev()
            .take(keep)
            .map(|r| compact_goal_result(r, 400))
            .collect();
        obj.insert("results_count".into(), json!(total));
        if total > keep {
            obj.insert("omitted_older_results".into(), json!(total - keep));
        }
        obj.insert("results".into(), Value::Array(recent));
    }
    let mut out = Map::new();
    for key in ["project", "goals_digest"] {
        if let Some(v) = val.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    out.insert("goal".into(), goal);
    Value::Object(out)
}

fn goal_status_rank(status: Option<&str>) -> u8 {
    match status {
        Some("active") => 0,
        Some("proposed") => 1,
        Some("paused") => 2,
        Some("achieved") => 3,
        Some("declined") => 4,
        Some("superseded") => 5,
        _ => 6,
    }
}

fn compact_goal_summary(goal: &Value) -> Value {
    let Some(obj) = goal.as_object() else {
        return goal.clone();
    };
    let mut out = Map::new();
    for key in [
        "id",
        "title",
        "status",
        "priority",
        "recommended_profile",
        "source",
        "created_at",
        "updated_at",
        "base_commit",
        "superseded_by",
    ] {
        if let Some(v) = obj.get(key)
            && !v.is_null()
        {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(rationale) = obj.get("rationale").and_then(Value::as_str) {
        let (short, cut) = truncate_chars(rationale, 360);
        out.insert("rationale".into(), Value::String(short));
        if cut {
            out.insert("rationale_truncated".into(), json!(true));
        }
    }
    if let Some(note) = obj.get("operator_note").and_then(Value::as_str) {
        let (short, cut) = truncate_chars(note, 360);
        out.insert("operator_note".into(), Value::String(short));
        if cut {
            out.insert("operator_note_truncated".into(), json!(true));
        }
    }
    if let Some(criteria) = obj.get("success_criteria").and_then(Value::as_array) {
        let (short, omitted) = compact_string_list(criteria, 4, 200);
        out.insert("success_criteria".into(), Value::Array(short));
        if omitted > 0 {
            out.insert("omitted_criteria".into(), json!(omitted));
        }
    }
    if let Some(plan) = obj.get("measurement_plan").and_then(Value::as_array)
        && !plan.is_empty()
    {
        let (short, omitted) = compact_string_list(plan, 3, 180);
        out.insert("measurement_plan".into(), Value::Array(short));
        if omitted > 0 {
            out.insert("omitted_measurements".into(), json!(omitted));
        }
    }
    if let Some(results) = obj.get("results").and_then(Value::as_array) {
        out.insert("results_count".into(), json!(results.len()));
        if !results.is_empty() {
            let recent: Vec<Value> = results
                .iter()
                .rev()
                .take(2)
                .map(|r| compact_goal_result(r, 200))
                .collect();
            out.insert("recent_results".into(), Value::Array(recent));
        }
    }
    Value::Object(out)
}

fn compact_goals_list(mut val: Value, include_all: bool) -> Value {
    let Some(goals) = val.get_mut("goals").and_then(Value::as_array_mut) else {
        return val;
    };
    let mut omitted_terminal = 0usize;
    if !include_all {
        let before = goals.len();
        goals.retain(|g| matches!(g["status"].as_str(), Some("active" | "proposed" | "paused")));
        omitted_terminal = before.saturating_sub(goals.len());
    }
    goals.sort_by(|a, b| {
        let ra = goal_status_rank(a["status"].as_str());
        let rb = goal_status_rank(b["status"].as_str());
        ra.cmp(&rb)
            .then_with(|| {
                if ra == 0 {
                    let pa = a["priority"].as_u64().unwrap_or(u64::MAX);
                    let pb = b["priority"].as_u64().unwrap_or(u64::MAX);
                    pa.cmp(&pb)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| {
                let ta = a["updated_at"]
                    .as_str()
                    .or_else(|| a["created_at"].as_str())
                    .unwrap_or("");
                let tb = b["updated_at"]
                    .as_str()
                    .or_else(|| b["created_at"].as_str())
                    .unwrap_or("");
                tb.cmp(ta)
            })
    });
    let compacted: Vec<Value> = goals.iter().map(compact_goal_summary).collect();
    *goals = compacted;
    if !include_all {
        val["omitted_terminal_goals"] = json!(omitted_terminal);
    }
    val["hint"] = json!(
        "Pass goal_id to inspect full rationale, criteria, operator_note, and result history for one goal."
    );
    val
}

fn compact_single_finding_response(val: &Value, finding_id: &str) -> Value {
    let Some(findings) = val.get("findings").and_then(Value::as_array) else {
        return val.clone();
    };
    let Some(found) = findings
        .iter()
        .find(|f| f["id"].as_str() == Some(finding_id))
    else {
        return json!({
            "ok": false,
            "error": format!("Finding {finding_id} not found"),
        });
    };
    let mut out = Map::new();
    for key in ["project", "findings_digest"] {
        if let Some(v) = val.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    out.insert("finding".into(), found.clone());
    Value::Object(out)
}

fn compact_finding_summary(finding: &Value) -> Value {
    let Some(obj) = finding.as_object() else {
        return finding.clone();
    };
    let mut out = Map::new();
    for key in [
        "id",
        "recorded_at",
        "task",
        "conclusion",
        "base_commit",
        "superseded_by",
    ] {
        if let Some(v) = obj.get(key)
            && !v.is_null()
        {
            out.insert(key.into(), v.clone());
        }
    }
    for (key, limit) in [
        ("task_title", 120),
        ("question", 220),
        ("hypothesis", 220),
        ("measured_result", 300),
        ("follow_up", 220),
    ] {
        if let Some(text) = obj.get(key).and_then(Value::as_str) {
            out.insert(key.into(), Value::String(truncate_chars(text, limit).0));
        }
    }
    if let Some(questions) = obj.get("open_questions").and_then(Value::as_array)
        && !questions.is_empty()
    {
        let (short, _) = compact_string_list(questions, 2, 160);
        out.insert("open_questions".into(), Value::Array(short));
    }
    if let Some(refs) = obj.get("evidence_refs").and_then(Value::as_array) {
        out.insert("evidence_refs_count".into(), json!(refs.len()));
    }
    if obj.get("probe_log").is_some_and(|v| !v.is_null()) {
        out.insert("has_probe_log".into(), json!(true));
    }
    Value::Object(out)
}

fn compact_findings_list(mut val: Value, task_filter: Option<&str>, limit: usize) -> Value {
    if let Some(tid) = task_filter
        && let Some(findings) = val.get_mut("findings").and_then(Value::as_array_mut)
    {
        findings.retain(|f| f["task"].as_str() == Some(tid));
    }
    trim_newest_first(&mut val, "findings", limit);
    if let Some(findings) = val.get_mut("findings").and_then(Value::as_array_mut) {
        *findings = findings.iter().map(compact_finding_summary).collect();
    }
    val["hint"] =
        json!("Pass finding_id to inspect full probe, prediction, probe_log, and evidence_refs.");
    val
}

fn compact_older_appraisal(appraisal: &Value) -> Value {
    let Some(obj) = appraisal.as_object() else {
        return appraisal.clone();
    };
    let mut out = Map::new();
    for key in [
        "id",
        "recorded_at",
        "base_commit",
        "reason",
        "proposed_goals",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(summary) = obj.get("state_summary").and_then(Value::as_str) {
        out.insert(
            "state_summary".into(),
            Value::String(truncate_chars(summary, 400).0),
        );
    }
    if let Some(caps) = obj.get("verified_capabilities").and_then(Value::as_array) {
        out.insert("verified_capabilities_count".into(), json!(caps.len()));
    }
    if let Some(gaps) = obj.get("gaps").and_then(Value::as_array) {
        out.insert("gaps_count".into(), json!(gaps.len()));
    }
    if let Some(assessments) = obj.get("goal_assessments").and_then(Value::as_array) {
        let short: Vec<Value> = assessments
            .iter()
            .map(|a| {
                let mut row = Map::new();
                for k in ["goal_id", "status"] {
                    if let Some(v) = a.get(k) {
                        row.insert(k.into(), v.clone());
                    }
                }
                if let Some(s) = a.get("summary").and_then(Value::as_str) {
                    row.insert("summary".into(), Value::String(truncate_chars(s, 160).0));
                }
                Value::Object(row)
            })
            .collect();
        out.insert("goal_assessments".into(), Value::Array(short));
    }
    Value::Object(out)
}

fn compact_appraisals(mut val: Value, limit: usize) -> Value {
    if let Some(obj) = val.as_object_mut() {
        // `appraisals[0]` is already the newest appraisal after trimming; removing
        // the duplicate top-level `latest` avoids doubling payload size.
        obj.remove("latest");
    }
    trim_newest_first(&mut val, "appraisals", limit);
    if let Some(appraisals) = val.get_mut("appraisals").and_then(Value::as_array_mut) {
        for entry in appraisals.iter_mut().skip(1) {
            *entry = compact_older_appraisal(entry);
        }
    }
    val
}

fn compact_local_execution(local: &Value) -> Value {
    let Some(mut obj) = local.as_object().cloned() else {
        return local.clone();
    };
    if let Some(progress) = obj.get_mut("progress").and_then(Value::as_object_mut) {
        for role in ["worker", "verification", "review"] {
            if let Some(entry) = progress.get_mut(role).and_then(Value::as_object_mut)
                && let Some(detail) = entry.get("detail").and_then(Value::as_str)
            {
                let (short, cut) = truncate_chars(detail, 1200);
                if cut {
                    entry.insert("detail".into(), Value::String(short));
                    entry.insert("detail_truncated".into(), json!(true));
                }
            }
        }
    }
    Value::Object(obj)
}

fn compact_task_record(task: &Value) -> Value {
    let Some(obj) = task.as_object() else {
        return task.clone();
    };
    let mut out = Map::new();
    // Always preserve lifecycle, authority, claim, review, decision, integration,
    // retirement, and question state verbatim before any prose fields.
    for key in [
        "title",
        "revision",
        "base",
        "approval",
        "claim",
        "question",
        "answers",
        "candidate",
        "checkpoint",
        "review",
        "decision",
        "integration",
        "rebase",
        "retired",
        "released",
        "stopped",
        "ledger",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(body) = obj.get("body").and_then(Value::as_str) {
        let (short, cut) = truncate_chars(body, 1200);
        out.insert("body".into(), Value::String(short));
        if cut {
            out.insert("body_truncated".into(), json!(true));
            out.insert("body_bytes".into(), json!(body.len()));
        }
    }
    if let Some(mission) = obj.get("mission").and_then(Value::as_object) {
        let mut compact = Map::new();
        if let Some(id) = mission.get("id") {
            compact.insert("id".into(), id.clone());
        }
        if let Some(text) = mission.get("mission").and_then(Value::as_str) {
            compact.insert("mission_bytes".into(), json!(text.len()));
            compact.insert("excerpt".into(), Value::String(truncate_chars(text, 300).0));
        }
        out.insert("mission".into(), Value::Object(compact));
    }
    if let Some(plan_wrap) = obj.get("plan").and_then(Value::as_object) {
        let mut compact = Map::new();
        for k in ["id", "phase", "revision", "run"] {
            if let Some(v) = plan_wrap.get(k) {
                compact.insert(k.into(), v.clone());
            }
        }
        if let Some(plan) = plan_wrap.get("plan").and_then(Value::as_object) {
            let mut inner = Map::new();
            if let Some(steps) = plan.get("steps").and_then(Value::as_array) {
                let (short, omitted) = compact_string_list(steps, 8, 200);
                inner.insert("steps".into(), Value::Array(short));
                if omitted > 0 {
                    inner.insert("omitted_steps".into(), json!(omitted));
                }
            }
            for k in ["gaps", "baseline_failures", "baseline_deferred"] {
                if let Some(v) = plan.get(k) {
                    inner.insert(k.into(), v.clone());
                }
            }
            if let Some(cov) = plan.get("coverage").and_then(Value::as_array) {
                inner.insert("coverage_count".into(), json!(cov.len()));
            }
            compact.insert("plan".into(), Value::Object(inner));
        }
        out.insert("plan".into(), Value::Object(compact));
    }
    if let Some(windows) = obj.get("windows").and_then(Value::as_array) {
        let total = windows.len();
        let keep = 4usize;
        let start = total.saturating_sub(keep);
        let compact: Vec<Value> = windows[start..]
            .iter()
            .map(|w| {
                let mut row = Map::new();
                for k in [
                    "id",
                    "window",
                    "title",
                    "status",
                    "closed_by",
                    "worker",
                    "verification",
                    "review",
                    "ledger_ids",
                ] {
                    if let Some(v) = w.get(k)
                        && !v.is_null()
                    {
                        row.insert(k.into(), v.clone());
                    }
                }
                if let Some(goal) = w.get("goal").and_then(Value::as_str) {
                    row.insert("goal".into(), Value::String(truncate_chars(goal, 300).0));
                }
                if let Some(summary) = w.get("summary").and_then(Value::as_str) {
                    row.insert(
                        "summary".into(),
                        Value::String(truncate_chars(summary, 360).0),
                    );
                }
                Value::Object(row)
            })
            .collect();
        if start > 0 {
            out.insert("omitted_older_windows".into(), json!(start));
        }
        out.insert("windows".into(), Value::Array(compact));
    }
    if let Some(refinements) = obj.get("refinements").and_then(Value::as_array) {
        let total = refinements.len();
        if total > 2 {
            out.insert("refinements_count".into(), json!(total));
            out.insert(
                "refinements".into(),
                Value::Array(refinements[total - 2..].to_vec()),
            );
        } else {
            out.insert("refinements".into(), Value::Array(refinements.clone()));
        }
    }
    Value::Object(out)
}

fn compact_task_detail(detail: Value) -> Value {
    let Some(obj) = detail.as_object() else {
        return detail;
    };
    let mut out = Map::new();
    for key in ["id", "freshness", "observed_at", "error", "view"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(local) = obj.get("local_execution") {
        out.insert("local_execution".into(), compact_local_execution(local));
    }
    if let Some(task) = obj.get("task") {
        out.insert("task".into(), compact_task_record(task));
    }
    Value::Object(out)
}

fn compact_frontier(frontier: &Value) -> Value {
    let Some(obj) = frontier.as_object() else {
        return frontier.clone();
    };
    let mut out = Map::new();
    for key in [
        "run",
        "status",
        "detail",
        "blocks_completed",
        "max_blocks",
        "current_task",
        "auto_advance",
        "started_at",
        "finished_at",
        "pending_proposals",
        "pending_directives",
        "recorded_outcomes",
        "retries_used",
        "resumes",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(blocks) = obj.get("blocks").and_then(Value::as_array) {
        let compact: Vec<Value> = blocks
            .iter()
            .map(|b| {
                let mut row = Map::new();
                for k in [
                    "index",
                    "task",
                    "title",
                    "goal_id",
                    "effective_profile",
                    "phase",
                    "mission_status",
                    "boundary_decision",
                    "integrated",
                    "released",
                    "retired",
                    "detail",
                ] {
                    if let Some(v) = b.get(k)
                        && !v.is_null()
                    {
                        row.insert(k.into(), v.clone());
                    }
                }
                Value::Object(row)
            })
            .collect();
        out.insert("blocks".into(), Value::Array(compact));
    }
    if let Some(grooms) = obj.get("grooms").and_then(Value::as_array) {
        let compact: Vec<Value> = grooms
            .iter()
            .rev()
            .take(3)
            .map(|g| {
                let mut row = Map::new();
                for k in ["status", "total_proposals", "published_tasks", "reason"] {
                    if let Some(v) = g.get(k) {
                        row.insert(k.into(), v.clone());
                    }
                }
                Value::Object(row)
            })
            .collect();
        out.insert("recent_grooms".into(), Value::Array(compact));
    }
    Value::Object(out)
}

fn compact_overview(mut overview: Value) -> Value {
    if let Some(obj) = overview.as_object_mut()
        && let Some(frontier) = obj.get("frontier")
        && frontier.is_object()
    {
        obj.insert("frontier".into(), compact_frontier(frontier));
    }
    overview
}

fn compact_board(board: Value, limit: usize) -> Value {
    let Some(obj) = board.as_object() else {
        return board;
    };
    let mut out = Map::new();
    for key in ["freshness", "observed_at", "error"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(frontier) = obj.get("frontier") {
        out.insert("frontier".into(), compact_frontier(frontier));
    }
    if let Some(tasks) = obj.get("tasks").and_then(Value::as_array) {
        let total = tasks.len();
        let start = total.saturating_sub(limit);
        let summary: Vec<Value> = tasks[start..]
            .iter()
            .map(|task| {
                let mut row = Map::new();
                for k in ["id", "title", "status", "latest", "suggested", "profile"] {
                    if let Some(v) = task.get(k) {
                        row.insert(k.into(), v.clone());
                    }
                }
                if let Some(boxes) = task.get("boxes").and_then(Value::as_array) {
                    row.insert("box_count".into(), json!(boxes.len()));
                    if let Some(last) = boxes.last() {
                        row.insert(
                            "last_box".into(),
                            json!({
                                "kind": last["kind"],
                                "label": last["label"],
                                "status": last["status"],
                                "at": last["at"],
                            }),
                        );
                    }
                }
                Value::Object(row)
            })
            .collect();
        out.insert("total_tasks".into(), json!(total));
        if start > 0 {
            out.insert("omitted_older_tasks".into(), json!(start));
        }
        out.insert("tasks".into(), Value::Array(summary));
    }
    Value::Object(out)
}

fn cap_tool_value(value: Value, max_bytes: usize) -> Value {
    let limit = max_bytes.max(4096);
    let Ok(serialized) = serde_json::to_string(&value) else {
        return value;
    };
    if serialized.len() <= limit {
        return value;
    }
    let keep = limit.saturating_sub(128);
    let mut end = keep.min(serialized.len());
    while end > 0 && !serialized.is_char_boundary(end) {
        end -= 1;
    }
    json!({
        "truncated": true,
        "original_bytes": serialized.len(),
        "content": &serialized[..end],
    })
}

async fn bounded<T>(
    deadline: Instant,
    cancel: &CancellationToken,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("devbot tool cancelled".into()),
        _ = tokio::time::sleep_until(deadline) => Err("devbot tool deadline expired".into()),
        result = future => result,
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
    use std::{collections::VecDeque, os::unix::fs::PermissionsExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    fn binding_omits_ephemeral_port_instance_and_token() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-devbot-bind-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let token_path = dir.join("token");
        fs::write(&token_path, "secret-token-value\n").unwrap();
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();

        let project = "7d960776-ef99-49f6-9577-1f1d3478b890".to_owned();
        let ws1 = DevbotWorkspace::open(
            DevbotTarget::Live {
                base_url: "http://127.0.0.1:41001".into(),
                instance: "inst-aaa".into(),
                project: project.clone(),
                token_file: token_path.clone(),
            },
            32768,
        )
        .unwrap();
        let ws2 = DevbotWorkspace::open(
            DevbotTarget::Live {
                base_url: "http://127.0.0.1:49999".into(),
                instance: "inst-bbb".into(),
                project,
                token_file: token_path.clone(),
            },
            32768,
        )
        .unwrap();
        assert_eq!(ws1.binding(), ws2.binding());
        let serialized = ws1.binding().to_string();
        assert!(!serialized.contains("secret-token"));
        assert!(!serialized.contains("41001"));
        assert!(!serialized.contains("inst-aaa"));

        // Non-loopback URL and overly permissive token files are refused.
        assert!(
            DevbotWorkspace::open(
                DevbotTarget::Live {
                    base_url: "http://192.168.1.2:8080".into(),
                    instance: "inst".into(),
                    project: "7d960776-ef99-49f6-9577-1f1d3478b890".into(),
                    token_file: token_path.clone(),
                },
                32768,
            )
            .is_err()
        );
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            DevbotWorkspace::open(
                DevbotTarget::Live {
                    base_url: "http://127.0.0.1:41001".into(),
                    instance: "inst".into(),
                    project: "7d960776-ef99-49f6-9577-1f1d3478b890".into(),
                    token_file: token_path,
                },
                32768,
            )
            .is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn simulated_devbot_runs_turn_with_proposal_card_and_resumes_session() {
        let dir = std::env::temp_dir().join(format!(
            "playtime-devbot-sim-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        let session_dir = dir.join("session");
        let project = "7d960776-ef99-49f6-9577-1f1d3478b890".to_owned();
        let ws = Arc::new(Mutex::new(
            DevbotWorkspace::open(DevbotTarget::Simulated { project }, 32768).unwrap(),
        ));
        let config = ConversationConfig {
            schema_version: 2,
            model: Sha256Digest::new("1".repeat(64)).unwrap(),
            workspace: Sha256Digest::new("2".repeat(64)).unwrap(),
            instructions: crate::prompt::AgentPrompt::Playtime.devbot_instructions(),
            inventory: ws.lock().await.inventory(),
            mode: RunMode::Simulation,
            execution: ExecutionConfig {
                tool_profile: ToolProfile::DevbotV1,
                tool_policy: ToolPolicy::Simulation,
                sampling_seed: 42,
                limits: CommonLimits {
                    wall_seconds: 120.try_into().unwrap(),
                    generated_tokens: 4096.try_into().unwrap(),
                    tokens_per_call: 512.try_into().unwrap(),
                    context_tokens: 65536.try_into().unwrap(),
                    model_seconds: 60.try_into().unwrap(),
                    command_seconds: 30.try_into().unwrap(),
                    output_bytes: 8192.try_into().unwrap(),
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
                        "tool_calls": [{
                            "function": {"name": "devbot_overview", "arguments": {}}
                        }]
                    }),
                    prompt_tokens: Some(200),
                    generated_tokens: Some(20),
                    done: true,
                },
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "function": {
                                "name": "devbot_propose_action",
                                "arguments": {
                                    "action": "goal_approve",
                                    "input": {"goal_id": "22222222-2222-4222-8222-222222222222", "priority": 2},
                                    "rationale": "Approve the proposed follow-up goal."
                                }
                            }
                        }]
                    }),
                    prompt_tokens: Some(300),
                    generated_tokens: Some(40),
                    done: true,
                },
                ModelResponse {
                    message: json!({
                        "role": "assistant",
                        "content": "Prepared a preview card to approve the proposed follow-up goal. Review and confirm when ready."
                    }),
                    prompt_tokens: Some(400),
                    generated_tokens: Some(25),
                    done: true,
                },
            ]),
        };
        let effects = Arc::new(Mutex::new(DevbotEffects {
            inner: scripted,
            workspace: ws,
        }));
        let (tx, mut rx) = runtime::events();
        let done = runtime::run_turn(
            session,
            "Check status and prepare approval for the proposed goal.".into(),
            effects,
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(done.result.reason, StopReason::AgentFinished);
        assert!(done.session.is_some());

        let mut saw_proposal = false;
        while let Ok(event) = rx.try_recv() {
            if let runtime::Event::ToolResult { value } = event
                && value["proposal"]["action"] == "goal_approve"
                && value["proposal"]["status"] == "pending_operator_confirmation"
            {
                saw_proposal = true;
            }
        }
        assert!(
            saw_proposal,
            "expected structured proposal card in ToolResult stream"
        );

        // Session reopens cleanly from disk with the same config once released.
        drop(done.session);
        let reopened = Session::open(&session_dir, &config).unwrap();
        assert_eq!(reopened.checkpoint().unwrap().history.exchanges.len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_devbot_client_authenticates_reads_and_creates_frozen_preview() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_token = "scoped-chat-token-1234";
        let expected_instance = "deadbeef00112233";
        let project = "7d960776-ef99-49f6-9577-1f1d3478b890".to_owned();
        let preview_uuid = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                assert!(req.contains(&format!("authorization: Bearer {expected_token}")));
                assert!(req.contains(&format!("x-devbot-service-instance: {expected_instance}")));

                let (status, body) = if first_line.starts_with("GET /v1/status ") {
                    ("200 OK", json!({"instance": expected_instance}).to_string())
                } else if first_line.contains("/overview ") {
                    ("200 OK", json!({"project": "7d960776-ef99-49f6-9577-1f1d3478b890", "freshness": "observed"}).to_string())
                } else if first_line.starts_with("POST /v1/previews ") {
                    (
                        "202 Accepted",
                        json!({
                            "id": preview_uuid,
                            "project": "7d960776-ef99-49f6-9577-1f1d3478b890",
                            "task": null,
                            "action": "queue_note",
                            "label": "Queue steering note",
                            "effects": ["Queue one-shot steering note for the next grooming boundary."],
                            "input": {"text": "Focus on gap gyms next."}
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", json!({"error": "not found"}).to_string())
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Devbot-Service-Instance: {expected_instance}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "playtime-devbot-live-{}",
            playtime_local::Token::generate().unwrap().expose()
        ));
        fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("chat.token");
        fs::write(&token_file, expected_token).unwrap();
        fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();

        let mut ws = DevbotWorkspace::open(
            DevbotTarget::Live {
                base_url: format!("http://127.0.0.1:{}", addr.port()),
                instance: expected_instance.into(),
                project,
                token_file,
            },
            32768,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let cancel = CancellationToken::new();
        ws.check_ready(deadline, cancel.clone()).await.unwrap();

        let Outcome::Tool(overview) = ws
            .execute_tool(
                &ToolRequest {
                    name: "devbot_overview".into(),
                    arguments: json!({}),
                },
                deadline,
                cancel.clone(),
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(overview["freshness"], "observed");

        let Outcome::Tool(proposed) = ws
            .execute_tool(
                &ToolRequest {
                    name: "devbot_propose_action".into(),
                    arguments: json!({
                        "action": "queue_note",
                        "input": {"text": "Focus on gap gyms next."},
                        "rationale": "Steer the next grooming step."
                    }),
                },
                deadline,
                cancel,
            )
            .await
        else {
            panic!("expected tool result");
        };
        assert_eq!(proposed["ok"], true);
        assert_eq!(proposed["proposal"]["preview_id"], preview_uuid);
        assert_eq!(proposed["proposal"]["action"], "queue_note");
        assert_eq!(
            proposed["proposal"]["status"],
            "pending_operator_confirmation"
        );

        server.await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_goals_keeps_large_active_and_proposed_goals_under_cap_and_supports_goal_id() {
        let results: Vec<Value> = (0..24)
            .map(|i| {
                json!({
                    "recorded_at": format!("2026-12-25T10:{i:02}:00Z"),
                    "kind": "integrated",
                    "task": format!("00000000-0000-4000-8000-{i:012}"),
                    "summary": format!("Block {i} result: {}", "detailed verification metrics ".repeat(18)),
                })
            })
            .collect();
        let raw = json!({
            "project": "7d960776-ef99-49f6-9577-1f1d3478b890",
            "goals_digest": "a".repeat(64),
            "goals": [
                {
                    "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                    "status": "achieved",
                    "title": "Done goal",
                    "updated_at": "2026-12-25T08:00:00Z",
                    "rationale": "r".repeat(1200),
                    "results": results,
                },
                {
                    "id": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                    "status": "proposed",
                    "title": "Proposed follow-up",
                    "updated_at": "2026-12-25T11:00:00Z",
                    "rationale": "Proposed follow-up rationale.",
                    "success_criteria": ["Criterion 1"],
                    "results": [],
                },
                {
                    "id": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                    "status": "active",
                    "priority": 2,
                    "title": "Secondary active goal",
                    "updated_at": "2026-12-25T09:00:00Z",
                    "rationale": "x".repeat(1500),
                    "operator_note": "n".repeat(1500),
                    "success_criteria": ["c1", "c2", "c3", "c4", "c5", "c6"],
                    "results": results,
                },
                {
                    "id": "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
                    "status": "active",
                    "priority": 1,
                    "title": "Primary active goal",
                    "updated_at": "2026-12-25T12:00:00Z",
                    "rationale": "Speed up planner.",
                    "operator_note": "Keep zero behavioral change.",
                    "results": results,
                }
            ]
        });
        assert!(serde_json::to_string(&raw).unwrap().len() > 20_000);

        let list = compact_goals_list(raw.clone(), false);
        let list_json = serde_json::to_string(&list).unwrap();
        assert!(
            list_json.len() < 8_192,
            "compacted goals list was {} bytes",
            list_json.len()
        );
        assert_eq!(list["omitted_terminal_goals"], 1);
        let goals = list["goals"].as_array().unwrap();
        assert_eq!(goals.len(), 3);
        // Active goals sorted by priority ascending first, then proposed.
        assert_eq!(goals[0]["id"], "dddddddd-dddd-4ddd-8ddd-dddddddddddd");
        assert_eq!(goals[1]["id"], "cccccccc-cccc-4ccc-8ccc-cccccccccccc");
        assert_eq!(goals[2]["id"], "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb");
        assert_eq!(goals[1]["results_count"], 24);
        assert_eq!(goals[1]["recent_results"].as_array().unwrap().len(), 2);
        assert_eq!(goals[1]["omitted_criteria"], 2);
        assert_eq!(goals[1]["operator_note_truncated"], true);

        // Single-goal lookup returns full untruncated rationale/operator_note and up to 12 results.
        let single = compact_single_goal_response(&raw, "cccccccc-cccc-4ccc-8ccc-cccccccccccc");
        assert_eq!(single["goal"]["rationale"].as_str().unwrap().len(), 1500);
        assert_eq!(
            single["goal"]["operator_note"].as_str().unwrap().len(),
            1500
        );
        assert_eq!(single["goal"]["results"].as_array().unwrap().len(), 12);
        assert_eq!(single["goal"]["omitted_older_results"], 12);
    }

    #[test]
    fn compact_findings_and_appraisals_fit_under_cap_and_support_filters() {
        let findings: Vec<Value> = (0..22)
            .map(|i| {
                json!({
                    "id": format!("11111111-1111-4111-8111-{i:012}"),
                    "recorded_at": format!("2026-12-25T10:{i:02}:00Z"),
                    "task": if i % 5 == 0 {
                        "22222222-2222-4222-8222-000000000001"
                    } else {
                        "22222222-2222-4222-8222-000000000002"
                    },
                    "task_title": format!("SMB-{i}: Detailed title"),
                    "conclusion": "supported",
                    "question": "q".repeat(400),
                    "hypothesis": "h".repeat(400),
                    "probe": "p".repeat(1200),
                    "measured_result": "m".repeat(800),
                    "follow_up": "f".repeat(400),
                    "evidence_refs": ["ref1", "ref2"],
                    "probe_log": {"exit_code": 0, "log_path": "a.log", "log_sha256": "0".repeat(64)}
                })
            })
            .collect();
        let raw_findings = json!({
            "project": "7d960776-ef99-49f6-9577-1f1d3478b890",
            "findings_digest": "b".repeat(64),
            "findings": findings,
        });
        assert!(serde_json::to_string(&raw_findings).unwrap().len() > 60_000);

        let list = compact_findings_list(raw_findings.clone(), None, 6);
        let list_json = serde_json::to_string(&list).unwrap();
        assert!(
            list_json.len() < 12_000,
            "findings list was {} bytes",
            list_json.len()
        );
        assert_eq!(list["findings"].as_array().unwrap().len(), 6);
        assert_eq!(list["omitted_older"], 16);
        assert_eq!(
            list["findings"][0]["id"],
            "11111111-1111-4111-8111-000000000021"
        );
        assert_eq!(list["findings"][0]["has_probe_log"], true);
        assert!(list["findings"][0].get("probe").is_none());

        let filtered = compact_findings_list(
            raw_findings.clone(),
            Some("22222222-2222-4222-8222-000000000001"),
            6,
        );
        assert_eq!(filtered["findings"].as_array().unwrap().len(), 5);

        let single =
            compact_single_finding_response(&raw_findings, "11111111-1111-4111-8111-000000000003");
        assert_eq!(single["finding"]["probe"].as_str().unwrap().len(), 1200);

        let appraisal = json!({
            "id": "33333333-3333-4333-8333-000000000001",
            "recorded_at": "2026-12-25T12:00:00Z",
            "base_commit": "4cc9151fca34d2d895e6abb185d2fcb81b115c9b",
            "reason": "boundary",
            "state_summary": "s".repeat(1200),
            "verified_capabilities": vec!["cap"; 12],
            "gaps": vec!["gap"; 12],
            "goal_assessments": [{"goal_id": "g1", "status": "advancing", "summary": "ok"}]
        });
        let raw_appraisals = json!({
            "project": "7d960776-ef99-49f6-9577-1f1d3478b890",
            "appraisals": [appraisal.clone(), appraisal.clone()],
            "latest": appraisal,
        });
        let compact = compact_appraisals(raw_appraisals, 1);
        assert!(compact.get("latest").is_none());
        assert_eq!(compact["appraisals"].as_array().unwrap().len(), 1);
        assert_eq!(compact["omitted_older"], 1);
    }

    #[test]
    fn compact_task_detail_preserves_lifecycle_state_and_worker_detail_under_cap() {
        let raw = json!({
            "id": "9a2ca2f2-1dff-8936-84e6-11e54301d251",
            "freshness": "observed",
            "observed_at": "2026-12-26T00:00:00Z",
            "view": {
                "status": "retired",
                "title": "SMB-889: Diagnose continuous World 1",
                "authorization_current": false,
                "candidate": null,
                "question": null,
                "workspace": null
            },
            "local_execution": {
                "worker_status": "blocked",
                "retirement_status": "cancelled",
                "release_status": "released",
                "progress": {
                    "worker": {
                        "status": "blocked",
                        "detail": "Blocked by Playtime 90s exec command cap on full continuous run."
                    }
                }
            },
            "task": {
                "title": "SMB-889: Diagnose continuous World 1",
                "revision": "9a2ca2f2-1dff-8936-84e6-11e54301d251",
                "base": "4cc9151fca34d2d895e6abb185d2fcb81b115c9b",
                "body": "B".repeat(4500),
                "mission": {
                    "id": "m1",
                    "mission": "M".repeat(4500)
                },
                "plan": {
                    "id": "p1",
                    "phase": "setup",
                    "plan": {
                        "steps": ["step 1", "step 2"],
                        "gaps": [],
                        "baseline_failures": [],
                        "baseline_deferred": [],
                        "coverage": vec![json!({"blob": "C".repeat(1500)}); 5]
                    }
                },
                "claim": null,
                "retired": {
                    "id": "87d74207-0000-4000-8000-000000000001",
                    "outcome": "cancelled",
                    "reason": "Blocked by 90s exec cap; close cleanly."
                },
                "released": true,
                "stopped": false,
                "windows": vec![json!({
                    "id": "w1",
                    "status": "blocked",
                    "goal": "G".repeat(600),
                    "summary": "S".repeat(600),
                    "compaction_pairs_sha256": "0".repeat(64)
                }); 6]
            }
        });
        assert!(serde_json::to_string(&raw).unwrap().len() > 20_000);

        let compacted = compact_task_detail(raw);
        let encoded = serde_json::to_string(&compacted).unwrap();
        assert!(
            encoded.len() < 8_192,
            "compacted task detail was {} bytes",
            encoded.len()
        );
        assert_eq!(compacted["view"]["status"], "retired");
        assert_eq!(compacted["task"]["retired"]["outcome"], "cancelled");
        assert_eq!(compacted["task"]["released"], true);
        assert_eq!(compacted["task"]["body_truncated"], true);
        assert_eq!(compacted["task"]["mission"]["mission_bytes"], 4500);
        assert_eq!(compacted["task"]["plan"]["plan"]["coverage_count"], 5);
        assert_eq!(compacted["task"]["omitted_older_windows"], 2);
        assert_eq!(compacted["task"]["windows"].as_array().unwrap().len(), 4);
        assert!(
            compacted["local_execution"]["progress"]["worker"]["detail"]
                .as_str()
                .unwrap()
                .contains("90s exec command cap")
        );
    }
}
