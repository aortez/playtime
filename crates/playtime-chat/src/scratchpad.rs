//! Reusable, per-session sandboxed Python 3 scratchpad (`scratch_run`,
//! `scratch_files`) backed by unprivileged Bubblewrap (`bwrap --unshare-all`).
//!
//! Designed to compose cleanly across Playtime presets (Mouse, Devbot, analyst
//! roles) via either [`ScratchpadEffects`] or direct ownership inside a
//! project adapter, with a read-only `/in` snapshot bridge and a read-write
//! `/scratch` workspace completely isolated from Playtime's session records.

use crate::{Result, runtime::Effects};
use image::ImageFormat;
use playtime_engine::{Effect, EffectKind, ImageAttachment, Outcome, ToolRequest};
use playtime_protocol::scratchpad::{
    DEFAULT_SCRATCH_TIMEOUT_S, MAX_SCRATCH_CODE_BYTES, MAX_SCRATCH_FILE_CONTENT_BYTES,
    MAX_SCRATCH_PREVIEW_IMAGES, MAX_SCRATCH_TIMEOUT_S, SCRATCH_FILES_TOOL, SCRATCH_RUN_TOOL,
    validate_relative_path,
};
use rustix::fs::{Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub const CAPABILITY: &str = "scratchpad-bwrap-python-v1";
pub const MAX_WORK_FILES: usize = 64;
pub const MAX_WORK_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_SINGLE_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_READ_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_STREAM_BYTES: usize = 16 * 1024;
pub const MAX_PREVIEW_IMAGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PREVIEW_IMAGE_DIM: u32 = 2048;
const TMPFS_BYTES: u64 = 16 * 1024 * 1024;
const SANDBOX_AS_BYTES: u64 = 1024 * 1024 * 1024;
const SANDBOX_NOFILE: u64 = 64;

const BOOTSTRAP_PY: &str = r#"
import io, json, os, resource, sys

def _set_limit(kind, soft):
    try:
        cur_soft, cur_hard = resource.getrlimit(kind)
        if cur_hard != resource.RLIM_INFINITY and soft > cur_hard:
            soft = cur_hard
        resource.setrlimit(kind, (soft, soft))
    except Exception:
        pass

req = json.loads(sys.stdin.read())
sys.stdin = io.StringIO("")
_set_limit(resource.RLIMIT_CPU, int(req["cpu_s"]))
_set_limit(resource.RLIMIT_FSIZE, int(req["fsize"]))
_set_limit(resource.RLIMIT_NOFILE, int(req["nofile"]))
_set_limit(resource.RLIMIT_AS, int(req["as_bytes"]))

if "/scratch" not in sys.path:
    sys.path.insert(0, "/scratch")
os.chdir("/scratch")

args = [str(a) for a in req.get("args", [])]
if req["mode"] == "script":
    path = os.path.join("/scratch", req["script"])
    with open(path, "r", encoding="utf-8") as fh:
        source = fh.read()
    filename = path
else:
    source = req["code"]
    filename = "<scratch>"

sys.argv = [filename] + args
ns = {"__name__": "__main__", "__file__": filename}
exec(compile(source, filename, "exec"), ns, ns)
"#;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchFileEntry {
    pub path: String,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub struct ScratchpadConfig {
    pub root: PathBuf,
    pub preview_dir: Option<PathBuf>,
    pub bwrap_bin: PathBuf,
    pub python_bin: PathBuf,
}

impl ScratchpadConfig {
    pub fn new(root: PathBuf, preview_dir: Option<PathBuf>) -> Self {
        Self {
            root,
            preview_dir,
            bwrap_bin: PathBuf::from("/usr/bin/bwrap"),
            python_bin: PathBuf::from("/usr/bin/python3"),
        }
    }
}

/// Per-session isolated scratchpad directory (`/scratch` RW + `/in` RO) with
/// Bubblewrap Python execution and safe host-side file/artifact bridges.
pub struct Scratchpad {
    root: PathBuf,
    work_dir: PathBuf,
    inputs_dir: PathBuf,
    preview_dir: Option<PathBuf>,
    bwrap_bin: PathBuf,
    python_bin: PathBuf,
}

impl Scratchpad {
    pub fn open(config: ScratchpadConfig) -> Result<Self> {
        ensure_private_dir(&config.root)?;
        let root = fs::canonicalize(&config.root)?;
        let work_dir = root.join("work");
        let inputs_dir = root.join("in");
        ensure_private_dir(&work_dir)?;
        ensure_private_dir(&inputs_dir)?;
        Ok(Self {
            root,
            work_dir,
            inputs_dir,
            preview_dir: config.preview_dir,
            bwrap_bin: config.bwrap_bin,
            python_bin: config.python_bin,
        })
    }

    pub fn is_scratch_tool(name: &str) -> bool {
        matches!(name, SCRATCH_RUN_TOOL | SCRATCH_FILES_TOOL)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    pub fn inputs_dir(&self) -> &Path {
        &self.inputs_dir
    }

    /// Publish a read-only binary snapshot into `/in/<rel_path>` for scripts to consume.
    pub fn publish_input_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<()> {
        let rel = validate_relative_path(rel_path, false)?;
        ensure_private_dir(&self.inputs_dir)?;
        let target = safe_target_path(&self.inputs_dir, &rel, true)?;
        write_atomic_private(&target, bytes)
    }

    /// Publish a read-only JSON snapshot into `/in/<rel_path>` for scripts to consume.
    pub fn publish_input_json(&self, rel_path: &str, value: &Value) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(value)?;
        self.publish_input_bytes(rel_path, &bytes)
    }

    /// Safely read a regular file from `/scratch/<rel_path>` without following symlinks.
    pub fn read_work_file_bytes(&self, rel_path: &str, max_bytes: usize) -> Result<Vec<u8>> {
        let rel = validate_relative_path(rel_path, false)?;
        read_nofollow(&self.work_dir, &rel, max_bytes)
    }

    /// List regular files in `/scratch` sorted lexicographically.
    pub fn list_work_files(&self) -> Result<Vec<ScratchFileEntry>> {
        let mut entries = Vec::new();
        collect_regular_files(&self.work_dir, "", &mut entries)?;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    /// List regular files in `/in` sorted lexicographically.
    pub fn list_input_files(&self) -> Result<Vec<ScratchFileEntry>> {
        let mut entries = Vec::new();
        collect_regular_files(&self.inputs_dir, "", &mut entries)?;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries)
    }

    /// Remove all files and subdirectories inside `/scratch` (keeping `/in` intact).
    pub fn clear_work(&self) -> Result<()> {
        if self.work_dir.exists() {
            for entry in fs::read_dir(&self.work_dir)? {
                let entry = entry?;
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)?;
                if meta.file_type().is_dir() {
                    fs::remove_dir_all(&path)?;
                } else {
                    fs::remove_file(&path)?;
                }
            }
        }
        Ok(())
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
                "error": "scratchpad tool cancelled or deadline expired",
            }));
        }
        let res = match request.name.as_str() {
            SCRATCH_RUN_TOOL => self.tool_run(&request.arguments, deadline, cancel).await,
            SCRATCH_FILES_TOOL => Ok(Outcome::Tool(self.tool_files(&request.arguments))),
            other => Ok(Outcome::Tool(json!({
                "ok": false,
                "error": format!("unknown scratchpad tool: {other}"),
            }))),
        };
        match res {
            Ok(outcome) => outcome,
            Err(err) => Outcome::Tool(json!({
                "ok": false,
                "error": err.to_string(),
            })),
        }
    }

    fn tool_files(&self, args: &Value) -> Value {
        let root_name = args
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("scratch");
        let root_dir = match root_name {
            "scratch" => &self.work_dir,
            "in" => &self.inputs_dir,
            other => {
                return json!({"ok": false, "error": format!("invalid root: {other}")});
            }
        };
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        match action {
            "list" => {
                let prefix = match args.get("path").and_then(Value::as_str) {
                    Some(p) => match validate_relative_path(p, true) {
                        Ok(rel) => rel,
                        Err(err) => return json!({"ok": false, "error": err}),
                    },
                    None => String::new(),
                };
                if root_name == "scratch" {
                    let _ = scrub_non_regular(&self.work_dir);
                }
                let mut files = Vec::new();
                if let Err(err) = collect_regular_files(root_dir, "", &mut files) {
                    return json!({"ok": false, "error": format!("failed to list files: {err}")});
                }
                if !prefix.is_empty() {
                    let dir_prefix = format!("{prefix}/");
                    files.retain(|f| f.path == prefix || f.path.starts_with(&dir_prefix));
                }
                files.sort_by(|a, b| a.path.cmp(&b.path));
                let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
                json!({
                    "ok": true,
                    "action": "list",
                    "root": root_name,
                    "count": files.len(),
                    "total_bytes": total_bytes,
                    "files": files,
                })
            }
            "read" => {
                let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                    return json!({"ok": false, "error": "scratch_files read requires path"});
                };
                let rel = match validate_relative_path(raw_path, false) {
                    Ok(rel) => rel,
                    Err(err) => return json!({"ok": false, "error": err}),
                };
                match read_nofollow(root_dir, &rel, MAX_READ_TEXT_BYTES + 1) {
                    Ok(mut bytes) => {
                        let truncated = bytes.len() > MAX_READ_TEXT_BYTES;
                        if truncated {
                            bytes.truncate(MAX_READ_TEXT_BYTES);
                        }
                        match String::from_utf8(bytes) {
                            Ok(content) => json!({
                                "ok": true,
                                "action": "read",
                                "root": root_name,
                                "path": rel,
                                "bytes": content.len(),
                                "truncated": truncated,
                                "content": content,
                            }),
                            Err(err) => {
                                let raw_len = err.into_bytes().len();
                                json!({
                                    "ok": false,
                                    "error": format!(
                                        "{rel} is binary ({raw_len} B read); inspect it in Python via scratch_run or attach it with preview_images"
                                    ),
                                })
                            }
                        }
                    }
                    Err(err) => json!({"ok": false, "error": format!("read failed: {err}")}),
                }
            }
            "write" => {
                if root_name != "scratch" {
                    return json!({"ok": false, "error": "root='in' is read-only"});
                }
                let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                    return json!({"ok": false, "error": "scratch_files write requires path"});
                };
                let rel = match validate_relative_path(raw_path, false) {
                    Ok(rel) => rel,
                    Err(err) => return json!({"ok": false, "error": err}),
                };
                let Some(content) = args.get("content").and_then(Value::as_str) else {
                    return json!({"ok": false, "error": "scratch_files write requires content"});
                };
                if content.len() > MAX_SCRATCH_FILE_CONTENT_BYTES {
                    return json!({
                        "ok": false,
                        "error": format!("content exceeds {} bytes", MAX_SCRATCH_FILE_CONTENT_BYTES),
                    });
                }
                let _ = scrub_non_regular(&self.work_dir);
                let existing = self.list_work_files().unwrap_or_default();
                let prev_bytes = existing
                    .iter()
                    .find(|f| f.path == rel)
                    .map_or(0, |f| f.bytes);
                let is_new = prev_bytes == 0 && !existing.iter().any(|f| f.path == rel);
                if is_new && existing.len() >= MAX_WORK_FILES {
                    return json!({
                        "ok": false,
                        "error": format!("scratch file limit ({MAX_WORK_FILES}) reached; delete unused files first"),
                    });
                }
                let total_after = existing
                    .iter()
                    .map(|f| f.bytes)
                    .sum::<u64>()
                    .saturating_sub(prev_bytes)
                    .saturating_add(content.len() as u64);
                if total_after > MAX_WORK_TOTAL_BYTES {
                    return json!({
                        "ok": false,
                        "error": format!("scratch quota ({MAX_WORK_TOTAL_BYTES} bytes) exceeded"),
                    });
                }
                let target = match safe_target_path(&self.work_dir, &rel, true) {
                    Ok(path) => path,
                    Err(err) => return json!({"ok": false, "error": err.to_string()}),
                };
                if let Err(err) = write_atomic_private(&target, content.as_bytes()) {
                    return json!({"ok": false, "error": format!("write failed: {err}")});
                }
                json!({
                    "ok": true,
                    "action": "write",
                    "root": "scratch",
                    "path": rel,
                    "bytes_written": content.len(),
                })
            }
            "delete" => {
                if root_name != "scratch" {
                    return json!({"ok": false, "error": "root='in' is read-only"});
                }
                let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
                    return json!({"ok": false, "error": "scratch_files delete requires path"});
                };
                let rel = match validate_relative_path(raw_path, false) {
                    Ok(rel) => rel,
                    Err(err) => return json!({"ok": false, "error": err}),
                };
                let target = match safe_target_path(&self.work_dir, &rel, false) {
                    Ok(path) => path,
                    Err(err) => return json!({"ok": false, "error": err.to_string()}),
                };
                match fs::symlink_metadata(&target) {
                    Ok(meta) if meta.file_type().is_file() => {
                        if let Err(err) = fs::remove_file(&target) {
                            return json!({"ok": false, "error": format!("delete failed: {err}")});
                        }
                        prune_empty_parents(&self.work_dir, target.parent());
                        json!({
                            "ok": true,
                            "action": "delete",
                            "root": "scratch",
                            "path": rel,
                            "deleted": true,
                        })
                    }
                    Ok(_) => json!({
                        "ok": false,
                        "error": format!("{rel} is not a regular file"),
                    }),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({
                        "ok": false,
                        "error": format!("{rel} not found"),
                    }),
                    Err(err) => json!({"ok": false, "error": format!("delete failed: {err}")}),
                }
            }
            other => {
                json!({"ok": false, "error": format!("invalid scratch_files action: {other}")})
            }
        }
    }

    async fn tool_run(
        &mut self,
        args: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Outcome> {
        let code = args.get("code").and_then(Value::as_str);
        let script = args.get("script").and_then(Value::as_str);
        if code.is_some() == script.is_some() {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": "scratch_run requires exactly one of code or script",
            })));
        }
        let payload = if let Some(src) = code {
            if src.trim().is_empty() || src.len() > MAX_SCRATCH_CODE_BYTES {
                return Ok(Outcome::Tool(json!({
                    "ok": false,
                    "error": format!("code must be 1..={MAX_SCRATCH_CODE_BYTES} bytes"),
                })));
            }
            ("code", src.to_owned())
        } else {
            let rel = match validate_relative_path(script.unwrap(), false) {
                Ok(rel) => rel,
                Err(err) => return Ok(Outcome::Tool(json!({"ok": false, "error": err}))),
            };
            // Verify script exists safely before spawning bwrap.
            if let Err(err) = read_nofollow(&self.work_dir, &rel, MAX_SCRATCH_FILE_CONTENT_BYTES) {
                return Ok(Outcome::Tool(json!({
                    "ok": false,
                    "error": format!("script {rel} unreadable: {err}"),
                })));
            }
            ("script", rel)
        };

        let cli_args: Vec<String> = args
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let requested_timeout = args
            .get("timeout_s")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(DEFAULT_SCRATCH_TIMEOUT_S)
            .clamp(1.0, MAX_SCRATCH_TIMEOUT_S);

        let preview_paths: Vec<String> = match args
            .get("preview_images")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .take(MAX_SCRATCH_PREVIEW_IMAGES)
                    .map(|v| {
                        v.as_str()
                            .ok_or("preview_images entries must be strings")
                            .and_then(|s| validate_relative_path(s, false))
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()
            })
            .transpose()
        {
            Ok(list) => list.unwrap_or_default(),
            Err(err) => return Ok(Outcome::Tool(json!({"ok": false, "error": err}))),
        };

        if !self.bwrap_bin.is_file() {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": format!("sandbox binary missing: {}", self.bwrap_bin.display()),
            })));
        }
        if !self.python_bin.is_file() {
            return Ok(Outcome::Tool(json!({
                "ok": false,
                "error": format!("python3 binary missing: {}", self.python_bin.display()),
            })));
        }

        ensure_private_dir(&self.work_dir)?;
        ensure_private_dir(&self.inputs_dir)?;
        let _ = scrub_non_regular(&self.work_dir);

        let cpu_s = (requested_timeout.ceil() as u64).saturating_add(1);
        let bootstrap_req = if payload.0 == "code" {
            json!({
                "mode": "code",
                "code": payload.1,
                "args": cli_args,
                "cpu_s": cpu_s,
                "fsize": MAX_SINGLE_FILE_BYTES,
                "as_bytes": SANDBOX_AS_BYTES,
                "nofile": SANDBOX_NOFILE,
            })
        } else {
            json!({
                "mode": "script",
                "script": payload.1,
                "args": cli_args,
                "cpu_s": cpu_s,
                "fsize": MAX_SINGLE_FILE_BYTES,
                "as_bytes": SANDBOX_AS_BYTES,
                "nofile": SANDBOX_NOFILE,
            })
        };
        let stdin_bytes = serde_json::to_vec(&bootstrap_req)?;

        let started = Instant::now();
        let effective_deadline = deadline.min(started + Duration::from_secs_f64(requested_timeout));

        let mut cmd = Command::new(&self.bwrap_bin);
        cmd.args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--setenv",
            "PYTHONDONTWRITEBYTECODE",
            "1",
            "--setenv",
            "PYTHONNOUSERSITE",
            "1",
            "--setenv",
            "OPENBLAS_NUM_THREADS",
            "1",
            "--setenv",
            "OMP_NUM_THREADS",
            "1",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/bin",
            "/bin",
            "--ro-bind-try",
            "/etc/alternatives",
            "/etc/alternatives",
            "--ro-bind-try",
            "/etc/ld.so.cache",
            "/etc/ld.so.cache",
            "--ro-bind-try",
            "/etc/fonts",
            "/etc/fonts",
            "--size",
            &TMPFS_BYTES.to_string(),
            "--tmpfs",
            "/tmp",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--bind",
        ])
        .arg(&self.work_dir)
        .arg("/scratch")
        .arg("--ro-bind")
        .arg(&self.inputs_dir)
        .arg("/in")
        .args(["--chdir", "/scratch", "--"])
        .arg(&self.python_bin)
        .args(["-I", "-u", "-c", BOOTSTRAP_PY])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let pid = child.id().and_then(|id| i32::try_from(id).ok());

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&stdin_bytes).await;
            let _ = stdin.shutdown().await;
        }
        let stdout_task =
            tokio::spawn(read_bounded(child.stdout.take().unwrap(), MAX_STREAM_BYTES));
        let stderr_task =
            tokio::spawn(read_bounded(child.stderr.take().unwrap(), MAX_STREAM_BYTES));

        let mut timed_out = false;
        let mut cancelled = false;
        let status = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                terminate_child(&mut child, pid).await
            }
            _ = tokio::time::sleep_until(effective_deadline) => {
                timed_out = true;
                terminate_child(&mut child, pid).await
            }
            res = child.wait() => res.ok(),
        };

        let (stdout_bytes, stdout_truncated) = stdout_task.await.unwrap_or_default();
        let (stderr_bytes, stderr_truncated) = stderr_task.await.unwrap_or_default();
        let duration_ms = started.elapsed().as_millis() as u64;

        let stripped_non_regular = scrub_non_regular(&self.work_dir).unwrap_or(0);
        let quota_warning = enforce_work_quota(&self.work_dir)
            .err()
            .map(|e| e.to_string());
        let files = self.list_work_files().unwrap_or_default();

        let exit_code = status.and_then(|s| s.code()).unwrap_or(-1);
        let ok = !timed_out && !cancelled && exit_code == 0 && quota_warning.is_none();

        let mut attached_images = Vec::new();
        let mut preview_meta = Vec::new();
        let mut preview_errors = Vec::new();
        if !cancelled {
            for rel in &preview_paths {
                match self.load_preview_image(rel) {
                    Ok((meta, img)) => {
                        preview_meta.push(meta);
                        attached_images.push(img);
                    }
                    Err(err) => {
                        preview_errors.push(json!({"path": rel, "error": err.to_string()}));
                    }
                }
            }
        }

        let mut result = json!({
            "ok": ok,
            "runtime": CAPABILITY,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "stdout": String::from_utf8_lossy(&stdout_bytes),
            "stderr": String::from_utf8_lossy(&stderr_bytes),
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "files": files,
        });
        if timed_out {
            result["timed_out"] = json!(true);
            result["error"] = json!(format!(
                "scratch_run timed out after {requested_timeout:.1}s"
            ));
        } else if cancelled {
            result["cancelled"] = json!(true);
            result["error"] = json!("scratch_run cancelled");
        } else if let Some(warn) = quota_warning {
            result["quota_exceeded"] = json!(true);
            result["error"] = json!(warn);
        }
        if stripped_non_regular > 0 {
            result["stripped_non_regular"] = json!(stripped_non_regular);
        }
        if !preview_meta.is_empty() {
            result["preview_images"] = json!(preview_meta);
        }
        if !preview_errors.is_empty() {
            result["preview_errors"] = json!(preview_errors);
        }

        if attached_images.is_empty() {
            Ok(Outcome::Tool(result))
        } else {
            Ok(Outcome::ToolWithImages {
                result,
                images: attached_images,
            })
        }
    }

    fn load_preview_image(&self, rel: &str) -> Result<(Value, ImageAttachment)> {
        let raw = self.read_work_file_bytes(rel, MAX_PREVIEW_IMAGE_BYTES)?;
        let format = image::guess_format(&raw)
            .map_err(|_| format!("{rel} is not a recognized image format"))?;
        let decoded = image::load_from_memory(&raw)
            .map_err(|e| format!("failed to decode image {rel}: {e}"))?;
        let w = decoded.width();
        let h = decoded.height();
        if w == 0 || h == 0 || w > MAX_PREVIEW_IMAGE_DIM || h > MAX_PREVIEW_IMAGE_DIM {
            return Err(
                format!("{rel} dimensions {w}x{h} outside 1..={MAX_PREVIEW_IMAGE_DIM}").into(),
            );
        }
        let (mime, ext, bytes) = if format == ImageFormat::Jpeg {
            ("image/jpeg", "jpg", raw)
        } else if format == ImageFormat::Png {
            ("image/png", "png", raw)
        } else {
            let mut png_bytes = Vec::new();
            decoded.write_to(&mut std::io::Cursor::new(&mut png_bytes), ImageFormat::Png)?;
            ("image/png", "png", png_bytes)
        };
        let label = format!("scratch:{rel}");
        let img = ImageAttachment::from_bytes(mime, &bytes, Some(w), Some(h), Some(label))
            .map_err(|e| e.0)?;
        if let Some(dir) = &self.preview_dir {
            let _ = ensure_private_dir(dir);
            let _ = write_atomic_private(&dir.join(format!("{}.{ext}", img.sha256)), &bytes);
        }
        let meta = json!({
            "path": rel,
            "width": w,
            "height": h,
            "bytes": bytes.len(),
            "ext": ext,
            "sha256": img.sha256,
        });
        Ok((meta, img))
    }
}

/// Composable `Effects` wrapper that adds `scratch_run` and `scratch_files` to
/// any Playtime preset without modifying the underlying project adapter.
pub struct ScratchpadEffects<E> {
    pub inner: E,
    pub scratchpad: Arc<Mutex<Scratchpad>>,
}

#[async_trait::async_trait]
impl<E: Effects> Effects for ScratchpadEffects<E> {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome {
        if let EffectKind::Tool(request) = &effect.kind
            && Scratchpad::is_scratch_tool(&request.name)
        {
            let mut scratch = self.scratchpad.lock().await;
            return scratch.execute_tool(request, deadline, cancel).await;
        }
        self.inner.execute(effect, deadline, cancel, chunks).await
    }

    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        self.inner.cleanup(deadline).await
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = (limit - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (out, truncated)
}

async fn terminate_child(
    child: &mut tokio::process::Child,
    pid: Option<i32>,
) -> Option<std::process::ExitStatus> {
    if let Some(raw) = pid
        && let Some(pgid) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
    let _ = child.kill().await;
    tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .ok()
        .and_then(|r| r.ok())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    Ok(())
}

/// Walk `root` component-by-component with `O_NOFOLLOW` so symlinks inside
/// `/scratch` or `/in` can never redirect host reads outside the root.
fn read_nofollow(root: &Path, rel: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let segments: Vec<&str> = rel.split('/').collect();
    let mut dir_fd = openat(
        rustix::fs::CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for seg in &segments[..segments.len() - 1] {
        dir_fd = openat(
            &dir_fd,
            *seg,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
    }
    let file_fd = openat(
        &dir_fd,
        segments[segments.len() - 1],
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut file = File::from(file_fd);
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(format!("{rel} is not a regular file").into());
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!("{rel} exceeds {max_bytes} bytes ({} B)", meta.len()).into());
    }
    let mut out = Vec::with_capacity(meta.len().min(max_bytes as u64) as usize);
    std::io::Read::by_ref(&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(format!("{rel} exceeds {max_bytes} bytes").into());
    }
    Ok(out)
}

/// Resolve `rel` inside `root` while rejecting any symlink component along the path.
fn safe_target_path(root: &Path, rel: &str, create_parents: bool) -> Result<PathBuf> {
    let segments: Vec<&str> = rel.split('/').collect();
    let mut cur = root.to_path_buf();
    for seg in &segments[..segments.len() - 1] {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!("invalid directory component in {rel}").into());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && create_parents => {
                fs::DirBuilder::new().mode(0o700).create(&cur)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    cur.push(segments[segments.len() - 1]);
    if let Ok(meta) = fs::symlink_metadata(&cur)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to follow symlink at {rel}").into());
    }
    Ok(cur)
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or("missing parent directory")?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid target filename")?;
    let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn collect_regular_files(dir: &Path, prefix: &str, out: &mut Vec<ScratchFileEntry>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel = if prefix.is_empty() {
            name_str.to_owned()
        } else {
            format!("{prefix}/{name_str}")
        };
        if meta.file_type().is_dir() {
            collect_regular_files(&path, &rel, out)?;
        } else if meta.file_type().is_file() {
            out.push(ScratchFileEntry {
                path: rel,
                bytes: meta.len(),
            });
        }
    }
    Ok(())
}

/// Remove any symlinks, FIFOs, sockets, or hidden temp files created inside `/scratch`.
fn scrub_non_regular(dir: &Path) -> Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let ft = meta.file_type();
        if ft.is_symlink() || (!ft.is_file() && !ft.is_dir()) {
            let _ = fs::remove_file(&path);
            removed += 1;
        } else if ft.is_dir() {
            removed += scrub_non_regular(&path)?;
        }
    }
    Ok(removed)
}

fn enforce_work_quota(work_dir: &Path) -> Result<()> {
    let mut files = Vec::new();
    collect_regular_files(work_dir, "", &mut files)?;
    if files.len() > MAX_WORK_FILES {
        return Err(format!(
            "scratch file count ({}) exceeded max {MAX_WORK_FILES}; delete files before continuing",
            files.len()
        )
        .into());
    }
    let mut total = 0u64;
    for f in &files {
        if f.bytes > MAX_SINGLE_FILE_BYTES {
            return Err(format!(
                "scratch file {} ({} B) exceeded max single-file size ({MAX_SINGLE_FILE_BYTES} B)",
                f.path, f.bytes
            )
            .into());
        }
        total = total.saturating_add(f.bytes);
    }
    if total > MAX_WORK_TOTAL_BYTES {
        return Err(format!(
            "scratch total size ({total} B) exceeded quota ({MAX_WORK_TOTAL_BYTES} B)"
        )
        .into());
    }
    Ok(())
}

fn prune_empty_parents(root: &Path, mut dir: Option<&Path>) {
    while let Some(cur) = dir {
        if cur == root {
            break;
        }
        if fs::remove_dir(cur).is_err() {
            break;
        }
        dir = cur.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    fn temp_scratchpad() -> (PathBuf, Scratchpad) {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("playtime-scratch-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let preview = dir.join("tool-images");
        let scratch =
            Scratchpad::open(ScratchpadConfig::new(dir.join("scratchpad"), Some(preview)))
                .expect("open scratchpad");
        (dir, scratch)
    }

    fn bwrap_available() -> bool {
        Path::new("/usr/bin/bwrap").is_file() && Path::new("/usr/bin/python3").is_file()
    }

    #[tokio::test]
    async fn scratch_files_crud_and_readonly_in_bridge() {
        let (dir, mut scratch) = temp_scratchpad();
        scratch
            .publish_input_json("vitals.json", &json!({"battery_v": 11.85}))
            .unwrap();

        let write_out = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_FILES_TOOL.into(),
                    arguments: json!({"action":"write","path":"helpers/calc.py","content":"VALUE = 42\n"}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = write_out else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["ok"], true, "{v}");

        let list_in = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_FILES_TOOL.into(),
                    arguments: json!({"action":"list","root":"in"}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = list_in else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["ok"], true);
        assert_eq!(v["count"], 1);
        assert_eq!(v["files"][0]["path"], "vitals.json");

        let write_in = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_FILES_TOOL.into(),
                    arguments: json!({"action":"write","root":"in","path":"x.txt","content":"nope"}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = write_in else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["ok"], false);

        let read_out = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_FILES_TOOL.into(),
                    arguments: json!({"action":"read","path":"helpers/calc.py"}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = read_out else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["ok"], true);
        assert_eq!(v["content"], "VALUE = 42\n");

        let del_out = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_FILES_TOOL.into(),
                    arguments: json!({"action":"delete","path":"helpers/calc.py"}),
                },
                Instant::now() + Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = del_out else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["ok"], true);
        assert!(scratch.list_work_files().unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scratch_run_executes_python_reads_in_generates_preview_and_isolates_host() {
        if !bwrap_available() {
            return;
        }
        let (dir, mut scratch) = temp_scratchpad();
        scratch
            .publish_input_json("vitals.json", &json!({"battery_v": 12.1}))
            .unwrap();

        let code = r#"
import json, os, socket
from PIL import Image, ImageDraw
import numpy as np

with open("/in/vitals.json") as f:
    v = json.load(f)

assert not os.path.exists("/home"), "host /home leaked"
try:
    with open("/in/mutate.txt", "w") as f:
        f.write("bad")
    raise AssertionError("/in should be read-only")
except OSError:
    pass

im = Image.new("1", (128, 32), 0)
ImageDraw.Draw(im).rectangle((4, 4, 123, 27), outline=1)
im.save("/scratch/oled.png")
arr = np.asarray(im, dtype=np.uint8)
print(f"battery={v['battery_v']} lit={int(arr.sum())}")
"#;
        let out = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_RUN_TOOL.into(),
                    arguments: json!({
                        "code": code,
                        "preview_images": ["oled.png"],
                    }),
                },
                Instant::now() + Duration::from_secs(15),
                CancellationToken::new(),
            )
            .await;
        let Outcome::ToolWithImages { result, images } = out else {
            panic!("expected ToolWithImages, got {out:?}");
        };
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["exit_code"], 0);
        assert!(
            result["stdout"]
                .as_str()
                .unwrap()
                .contains("battery=12.1 lit="),
            "{result}"
        );
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert_eq!(images[0].width, Some(128));
        assert_eq!(images[0].height, Some(32));
        let cached = dir
            .join("tool-images")
            .join(format!("{}.png", images[0].sha256));
        assert!(cached.is_file(), "preview should be cached for chat-ui");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scratch_run_strips_symlinks_and_enforces_timeout() {
        if !bwrap_available() {
            return;
        }
        let (dir, mut scratch) = temp_scratchpad();

        // Symlink created inside /scratch must be scrubbed and never readable on host.
        let sym_out = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_RUN_TOOL.into(),
                    arguments: json!({
                        "code": "import os; os.symlink('/etc/hostname', '/scratch/escape.txt')",
                    }),
                },
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = sym_out else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["stripped_non_regular"], 1, "{v}");
        assert!(scratch.read_work_file_bytes("escape.txt", 1024).is_err());

        // Timeout terminates cleanly without hanging.
        let slow_out = scratch
            .execute_tool(
                &ToolRequest {
                    name: SCRATCH_RUN_TOOL.into(),
                    arguments: json!({
                        "code": "import time; time.sleep(30)",
                        "timeout_s": 1.0,
                    }),
                },
                Instant::now() + Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await;
        let Outcome::Tool(v) = slow_out else {
            panic!("expected tool outcome");
        };
        assert_eq!(v["ok"], false, "{v}");
        assert_eq!(v["timed_out"], true, "{v}");

        let _ = fs::remove_dir_all(&dir);
    }
}
