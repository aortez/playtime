//! In-place project tools: commands run where this harness runs, as its account
//! and without a sandbox, in the project's actual checkout. They keep the Docker
//! bridge's tools and result keys. Only process ownership is scoped: each command
//! has its own process group, and before a turn ends the harness stops every
//! process it still parents, including orphaned descendants it adopts as a child
//! subreaper. As with host coding, harness records share the account with the
//! tools.
use crate::{Result, native_project, runtime::Effects};
use async_trait::async_trait;
use playtime_docker::ToolReply;
use playtime_engine::{Effect, EffectKind, Outcome, ToolRequest};
use playtime_local::{PrivateDirectory, Token};
use rustix::process::{Pid, Signal, WaitOptions};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, VecDeque},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::mpsc,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

pub const CAPABILITY: &str = "project-inplace-v1";
/// Each command's limits, as for the Docker worker.
pub const COMMAND_SECONDS: u64 = 90;
pub const OUTPUT_BYTES: u32 = 16384;
/// Tighter inline `exec` budget for bounded helpers (8 KiB head+tail per stream)
/// to conserve single-turn prompt context while spilling full output to scratch.
const HELPER_EXEC_OUTPUT_BYTES: usize = 8192;
/// Maximum full untruncated bytes spilled per stream when `exec` truncates.
const SPILL_LIMIT_BYTES: usize = 4 * 1024 * 1024;
/// The Docker bridge's argument bounds.
const COMMAND_BYTES: usize = 65536;
const WRITE_BYTES: usize = 131072;
/// Kept back from each tool deadline to return the result.
const RETURN_OVERHEAD: Duration = Duration::from_secs(1);
const BINARY: &str = "read_file only supports UTF-8 text; this file appears binary or is not UTF-8. Use exec to inspect metadata or compute a text summary. This interface cannot view images.";
const UNRESOLVED: &str = "in-place cleanup is unresolved; private active fence retained";

pub struct Workspace {
    root: PathBuf,
    identity: (u64, u64),
    scratch: Option<PathBuf>,
    environment: String,
    read_only: bool,
    state: Arc<PrivateDirectory>,
    fence_name: String,
    _lease: File,
    /// The private active fence is written: this turn has started commands.
    active: bool,
    /// The last cleanup couldn't prove that every process stopped.
    residual: bool,
    /// Commands that outlived SIGKILL's grace. Tokio still owns their statuses.
    stuck: Vec<Child>,
    /// Direct child PIDs owned by a higher-level orchestrator (e.g. Lead helper
    /// subprocesses) that `exec`'s post-command sweep must not reap.
    external_pids: Arc<Mutex<BTreeSet<i32>>>,
    /// Optional private directory outside the checkout where truncated `exec`
    /// streams spill their full output (up to `SPILL_LIMIT_BYTES`) so models can
    /// inspect omitted sections without re-running commands or mutating history.
    spill_dir: Option<PathBuf>,
    /// Monotonic counter naming spilled `exec` output files in `spill_dir`.
    exec_seq: u64,
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self._lease.unlock();
    }
}
impl Workspace {
    /// Admit the checkout and take the project lease that every backend shares.
    /// `environment` is the caller's identity for where the tools run, such as
    /// a container image; it binds the session but means nothing to Playtime.
    pub fn open(
        workspace: &Path,
        state: &Path,
        protected: &[PathBuf],
        environment: &str,
    ) -> Result<Self> {
        Self::open_with_mode(workspace, None, state, protected, environment, false)
    }

    /// Admit the checkout for a read-only in-place role. `write_file` is
    /// denied; callers running inside a container mount the checkout read-only.
    pub fn open_readonly(
        workspace: &Path,
        state: &Path,
        protected: &[PathBuf],
        environment: &str,
    ) -> Result<Self> {
        Self::open_with_mode(workspace, None, state, protected, environment, true)
    }

    /// Admit the checkout read-only together with a private writable `scratch`
    /// directory for a helper role. `write_file` is strictly confined to
    /// `scratch`; `read_file` and `exec` can inspect both `workspace` and
    /// `scratch`.
    pub fn open_helper(
        workspace: &Path,
        scratch: &Path,
        state: &Path,
        protected: &[PathBuf],
        environment: &str,
    ) -> Result<Self> {
        Self::open_with_mode(
            workspace,
            Some(scratch),
            state,
            protected,
            environment,
            true,
        )
    }

    /// Register an external set of managed child PIDs (such as Lead-owned
    /// helper subprocesses) so `exec`'s non-killing sweep does not reap them.
    pub fn with_external_pids(mut self, pids: Arc<Mutex<BTreeSet<i32>>>) -> Self {
        self.external_pids = pids;
        self
    }

    /// Set the private directory where truncated `exec` output spills its full
    /// stdout/stderr logs. Must live outside the project checkout.
    pub fn with_spill_dir(mut self, dir: PathBuf) -> Self {
        if !dir.starts_with(&self.root) {
            self.spill_dir = Some(dir);
        }
        self
    }

    fn open_with_mode(
        workspace: &Path,
        scratch: Option<&Path>,
        state: &Path,
        protected: &[PathBuf],
        environment: &str,
        read_only: bool,
    ) -> Result<Self> {
        if environment.is_empty()
            || environment.len() > 256
            || environment.chars().any(char::is_control)
        {
            return Err(
                "the environment identity must be 1 to 256 bytes without control characters".into(),
            );
        }
        let root = workspace.canonicalize()?;
        let metadata = fs::metadata(&root)?;
        if !metadata.is_dir() || root == Path::new("/") {
            return Err("the in-place workspace must be a directory other than /".into());
        }
        // Another account could change what these tools run as this one.
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o002 != 0 {
            return Err(
                "the in-place workspace must belong to this account and not be world-writable"
                    .into(),
            );
        }
        let scratch = match scratch {
            Some(dir) => {
                let canon = dir.canonicalize()?;
                let info = fs::metadata(&canon)?;
                if !info.is_dir() || canon == Path::new("/") {
                    return Err(
                        "the helper scratch directory must be a directory other than /".into(),
                    );
                }
                if info.uid() != rustix::process::geteuid().as_raw() || info.mode() & 0o002 != 0 {
                    return Err(
                        "the helper scratch directory must belong to this account and not be world-writable"
                            .into(),
                    );
                }
                if canon.starts_with(&root) || root.starts_with(&canon) {
                    return Err(
                        "the helper scratch directory must be disjoint from the project checkout"
                            .into(),
                    );
                }
                Some(canon)
            }
            None => None,
        };
        let mut protected = protected.to_vec();
        protected.extend([state.to_owned(), std::env::current_exe()?]);
        for path in protected {
            let canon = path.canonicalize()?;
            if canon.starts_with(&root) {
                return Err(
                    "the in-place workspace contains harness records or the running installation"
                        .into(),
                );
            }
            if let Some(scratch_dir) = &scratch
                && (canon.starts_with(scratch_dir) || scratch_dir.starts_with(&canon))
            {
                return Err(
                    "the helper scratch directory overlaps harness records or the running installation"
                        .into(),
                );
            }
        }
        // Share the other backends' device/inode lease and active fence name.
        // Read-only/helper roles take a shared lock so multiple concurrent
        // readers do not contend; editing roles take an exclusive lock.
        // Never interpret or clear an existing fence.
        let directory = PrivateDirectory::open(
            &state.join(format!("project-{}-{}", metadata.dev(), metadata.ino())),
            true,
        )?;
        let lease = if read_only {
            directory.try_lock_shared()?
        } else {
            directory.try_lock()?
        };
        let existing = directory.names()?;
        let unresolved = if read_only {
            existing.iter().any(|name| name == "active")
        } else {
            existing
                .iter()
                .any(|name| name == "active" || name.starts_with("active-ro-"))
        };
        if unresolved {
            return Err("project has unresolved owned tools; no automatic recovery".into());
        }
        let fence_name = if read_only {
            format!("active-ro-{}", &Token::generate()?.expose()[..8])
        } else {
            "active".into()
        };
        let spill_dir = scratch
            .as_ref()
            .map(|dir| dir.join(".playtime-tool-outputs"));
        Ok(Self {
            root,
            identity: (metadata.dev(), metadata.ino()),
            scratch,
            environment: environment.into(),
            read_only,
            state: Arc::new(directory),
            fence_name,
            _lease: lease,
            active: false,
            residual: false,
            stuck: vec![],
            external_pids: Arc::new(Mutex::new(BTreeSet::new())),
            spill_dir,
            exec_seq: 0,
        })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn scratch(&self) -> Option<&Path> {
        self.scratch.as_deref()
    }
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }
    pub fn binding(&self) -> Value {
        let mut binding = json!({"capability":CAPABILITY,"workspace":self.root,
            "workspace_identity":{"device":self.identity.0,"inode":self.identity.1},
            "uid":rustix::process::geteuid().as_raw(),"gid":rustix::process::getegid().as_raw(),
            "environment":self.environment});
        if self.read_only {
            binding["read_only"] = true.into();
        }
        if let Some(scratch) = &self.scratch {
            binding["scratch"] = json!(scratch);
        }
        binding
    }
    pub fn inventory(&self) -> String {
        if let Some(scratch) = &self.scratch {
            return format!(
                "In-place helper tools run where this harness runs, as uid {} gid {}, with the harness's environment and the account's normal filesystem, network and process permissions. The project checkout {} is READ-ONLY for you: do not modify source, builds, or Git state inside it. Your private writable scratch directory is {} (also exported as $PLAYTIME_SCRATCH_DIR, with checkout in $PLAYTIME_CHECKOUT_DIR). write_file writes strictly inside your scratch directory (relative paths resolve against scratch). read_file resolves relative paths against the project checkout and can also read absolute paths inside scratch. exec accepts cwd inside either the project checkout or scratch (defaulting to the project checkout); if your brief needs a custom build or patch, export HEAD into your scratch directory and build there. Commands use Bash without profile or rc files, with the inherited PATH and HOME. Each exec has its own process group, which is killed if the command times out, and any background processes are stopped when this turn ends. Do not edit harness records or the running installation.",
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
                self.root.display(),
                scratch.display()
            );
        }
        if self.read_only {
            return format!(
                "In-place read-only inspection tools run where this harness runs, as uid {} gid {}, with the harness's environment and the account's normal filesystem, network and process permissions. write_file is denied. The project checkout is {}; relative paths and the default working directory use it. Commands use Bash without profile or rc files, with the inherited PATH and HOME. Each exec has its own process group, which is killed if the command times out. exec returns once the command has exited and its output is closed, and any background processes are stopped when this turn ends. Do not edit source, persistent state, harness records or the running installation.",
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
                self.root.display()
            );
        }
        format!(
            "In-place project tools run where this harness runs, as uid {} gid {}, with the harness's environment and the account's normal filesystem, network and process permissions. There is no sandbox, and Playtime sets no memory, disk, CPU or process limits. The project checkout is {}; relative paths and the default working directory use it, and write_file stays inside it. Commands use Bash without profile or rc files, with the inherited PATH and HOME; discover the installed toolchains rather than guessing. Each exec has its own process group, which is killed if the command times out. exec returns once the command has exited and its output is closed, so redirect the output of background processes. Background processes keep running until this turn ends, when the harness stops them. Harness records live outside the checkout but are not isolated from these tools; do not edit them or the running installation.",
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
            self.root.display()
        )
    }
    /// Each turn: the checkout is still the admitted directory, and this process
    /// adopts orphaned descendants, so that cleanup can find them.
    async fn start(&mut self) -> Result<()> {
        if self.residual {
            return Err(UNRESOLVED.into());
        }
        let (root, identity) = (self.root.clone(), self.identity);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let info = fs::metadata(&root)?;
            if !info.is_dir()
                || (info.dev(), info.ino()) != identity
                || root.canonicalize()? != root
            {
                return Err("the in-place workspace changed after admission".into());
            }
            if !Path::new("/bin/bash").is_file() {
                return Err("in-place tools need /bin/bash".into());
            }
            proc_shows_this_process()?;
            rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
            Ok(())
        })
        .await?
    }
    pub async fn tool(
        &mut self,
        request: &ToolRequest,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<Value> {
        if self.residual {
            return Err(UNRESOLVED.into());
        }
        let reply = if let Some(message) = native_project::argument_error(&request.arguments) {
            error(message)
        } else if self.read_only && self.scratch.is_none() && request.name == "write_file" {
            error("write_file is denied in read-only mode")
        } else if request.name == "exec" {
            self.exec(&request.arguments, deadline, cancel).await?
        } else {
            let (root, write_root, request) = (
                self.root.clone(),
                self.scratch.clone().unwrap_or_else(|| self.root.clone()),
                request.clone(),
            );
            tokio::task::spawn_blocking(move || match request.name.as_str() {
                "read_file" => read_file(&root, &request.arguments),
                "write_file" => write_file(&write_root, &request.arguments),
                name => Err(format!("unknown tool: {name}").into()),
            })
            .await?
            .unwrap_or_else(|e| error(e.to_string()))
        };
        Ok(serde_json::to_value(reply)?)
    }
    async fn exec(
        &mut self,
        arguments: &Value,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<ToolReply> {
        let Some(command) = arguments["command"].as_str() else {
            return Ok(error("command must be a string"));
        };
        if command.len() > COMMAND_BYTES {
            return Ok(error(format!(
                "command must be a string of at most {COMMAND_BYTES} bytes"
            )));
        }
        let (root, scratch, cwd) = (
            self.root.clone(),
            self.scratch.clone(),
            arguments["cwd"].as_str().map(PathBuf::from),
        );
        let cwd = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let cwd = match cwd {
                Some(cwd) => match contained(&root, &cwd) {
                    Ok(path) => path,
                    Err(root_err) => match &scratch {
                        Some(scratch_root) => {
                            contained(scratch_root, &cwd).map_err(|_| root_err)?
                        }
                        None => return Err(root_err),
                    },
                },
                None => root,
            };
            if !cwd.is_dir() {
                return Err(format!("{}: not an existing directory", cwd.display()).into());
            }
            Ok(cwd)
        })
        .await?;
        let cwd = match cwd {
            Ok(cwd) => cwd,
            Err(e) => return Ok(error(e.to_string())),
        };
        // As in the Docker bridge, a requested timeout can only shorten the
        // limit, which leaves time to return the result before the deadline.
        let mut limit = deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(RETURN_OVERHEAD);
        if let Some(seconds) = arguments["timeout_seconds"].as_f64() {
            limit = limit.min(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX));
        }
        if limit.is_zero() || cancel.is_cancelled() {
            return Ok(error("no time remains for this command"));
        }
        self.fence().await?;
        let start = Instant::now();
        let mut command_builder = Command::new("/bin/bash");
        command_builder
            .args(["--noprofile", "--norc", "-o", "pipefail", "-c", command])
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        if let Some(scratch_dir) = &self.scratch {
            command_builder
                .env("PLAYTIME_CHECKOUT_DIR", &self.root)
                .env("PLAYTIME_SCRATCH_DIR", scratch_dir);
        }
        let spawned = command_builder.spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => return Ok(error(format!("the command could not start: {e}"))),
        };
        // Until Tokio reaps the leader, its PID is also this group's ID.
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .expect("an unreaped child has a PID");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        self.exec_seq += 1;
        let inline_limit = if self.scratch.is_some() {
            HELPER_EXEC_OUTPUT_BYTES
        } else {
            OUTPUT_BYTES as usize
        };
        let mut out_cap = StreamCapture::new(
            inline_limit,
            self.spill_dir
                .as_ref()
                .map(|dir| dir.join(format!("exec-{:03}-stdout.log", self.exec_seq))),
        );
        let mut err_cap = StreamCapture::new(
            inline_limit,
            self.spill_dir
                .as_ref()
                .map(|dir| dir.join(format!("exec-{:03}-stderr.log", self.exec_seq))),
        );
        let (mut out_open, mut err_open) = (true, true);
        let (mut a, mut b) = (vec![0; 65536], vec![0; 65536]);
        let stop = start + limit;
        let (mut timed_out, mut cancelled) = (false, false);
        while out_open || err_open {
            tokio::select! {
                read = stdout.read(&mut a), if out_open => match read {
                    Ok(n) if n > 0 => out_cap.push(&a[..n]),
                    _ => out_open = false,
                },
                read = stderr.read(&mut b), if err_open => match read {
                    Ok(n) if n > 0 => err_cap.push(&b[..n]),
                    _ => err_open = false,
                },
                _ = tokio::time::sleep_until(stop) => {
                    timed_out = true;
                    break;
                }
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
            }
        }
        if timed_out || cancelled {
            kill_group(group);
        }
        let grace = stop.max(Instant::now() + Duration::from_millis(10));
        let mut status = tokio::select! {
            status = child.wait() => Some(status?),
            _ = tokio::time::sleep_until(grace) => None,
            _ = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                None
            }
        };
        if status.is_none() {
            timed_out |= !cancelled;
            kill_group(group);
            status = tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .ok()
                .transpose()?;
        }
        let Some(status) = status else {
            self.stuck.push(child);
            return Ok(error(
                "the command did not stop after SIGKILL; this turn's cleanup stops it",
            ));
        };
        // Background processes keep running, but finished ones are reaped now,
        // as a container's init would.
        let skip = self.stuck_pids();
        let _ = tokio::task::spawn_blocking(move || sweep(&skip, false)).await;
        if cancelled {
            return Ok(error("the command was cancelled"));
        }
        let (stdout_text, out_truncated) = out_cap.finish();
        let (stderr_text, err_truncated) = err_cap.finish();
        Ok(ToolReply::Exec {
            stdout: stdout_text,
            stderr: stderr_text,
            exit_code: status
                .code()
                .map_or_else(|| -i64::from(status.signal().unwrap_or(0)), i64::from),
            timed_out,
            output_truncated: out_truncated || err_truncated,
            duration_seconds: (start.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        })
    }
    /// Record that this turn owns processes before it starts the first one.
    async fn fence(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        let marker = serde_json::to_vec(&json!({"capability":CAPABILITY,"binding":self.binding(),
            "controller_pid":rustix::process::getpid().as_raw_nonzero().get()}))?;
        let state = self.state.clone();
        let fence_name = self.fence_name.clone();
        tokio::task::spawn_blocking(move || state.write_new(&fence_name, &marker)).await??;
        self.active = true;
        Ok(())
    }
    fn stuck_pids(&self) -> Vec<i32> {
        let mut pids: Vec<i32> = self
            .stuck
            .iter()
            .filter_map(Child::id)
            .filter_map(|id| i32::try_from(id).ok())
            .collect();
        if let Ok(external) = self.external_pids.lock() {
            pids.extend(external.iter().copied());
        }
        pids
    }
    /// Stop every process this turn left: whatever this controller still
    /// parents, which as a child subreaper includes orphaned descendants. The
    /// in-place controller starts no other children. Each is killed and reaped
    /// by its own PID, never by waiting for any child, so Tokio keeps the
    /// statuses it tracks. Only proven cessation removes the fence.
    async fn release(&mut self, deadline: Instant) -> Vec<String> {
        if !self.active {
            return vec![];
        }
        loop {
            for child in &mut self.stuck {
                let _ = child.start_kill();
            }
            self.stuck
                .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            let skip = self.stuck_pids();
            match tokio::task::spawn_blocking(move || sweep(&skip, true)).await {
                Ok(Ok(0)) if self.stuck.is_empty() => break,
                Ok(Ok(_)) => (),
                _ => {
                    self.residual = true;
                    return vec![format!(
                        "in-place cleanup could not list this controller's processes; {UNRESOLVED}"
                    )];
                }
            }
            if Instant::now() >= deadline {
                self.residual = true;
                return vec![format!("in-place processes remain; {UNRESOLVED}")];
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let state = self.state.clone();
        let fence_name = self.fence_name.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || state.remove(&fence_name)).await,
            Ok(Ok(()))
        ) {
            self.residual = true;
            return vec![format!(
                "the in-place active fence could not be removed; {UNRESOLVED}"
            )];
        }
        self.active = false;
        self.residual = false;
        vec![]
    }
}

fn error(message: impl Into<String>) -> ToolReply {
    ToolReply::Error {
        error: message.into(),
        size_bytes: None,
    }
}

/// KV-cache-safe head + tail capture for a single `exec` stream.
///
/// While total bytes fit within `limit`, bytes accumulate verbatim with zero
/// disk I/O. Once output exceeds `limit`, the stream keeps the first 40%
/// (`head_cap`) and a rolling last 60% (`tail_cap`) and lazily spills up to
/// `SPILL_LIMIT_BYTES` of the full output to `spill_path` when configured.
struct StreamCapture {
    limit: usize,
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
    truncated: bool,
    spill_path: Option<PathBuf>,
    spill_file: Option<File>,
    spill_bytes: usize,
    spill_failed: bool,
}

impl StreamCapture {
    fn new(limit: usize, spill_path: Option<PathBuf>) -> Self {
        let head_cap = (limit * 2) / 5;
        let tail_cap = limit.saturating_sub(head_cap);
        Self {
            limit,
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
            truncated: false,
            spill_path,
            spill_file: None,
            spill_bytes: 0,
            spill_failed: false,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len());
        if !self.truncated {
            if self.head.len() + data.len() <= self.limit {
                self.head.extend_from_slice(data);
                return;
            }
            self.truncated = true;
            self.open_spill_and_flush_head();
            let overflow = if self.head.len() > self.head_cap {
                self.head.split_off(self.head_cap)
            } else {
                Vec::new()
            };
            self.push_tail(&overflow);
            if self.head.len() < self.head_cap {
                let take = (self.head_cap - self.head.len()).min(data.len());
                self.head.extend_from_slice(&data[..take]);
                self.write_spill(data);
                self.push_tail(&data[take..]);
                return;
            }
        }
        self.write_spill(data);
        self.push_tail(data);
    }

    fn push_tail(&mut self, data: &[u8]) {
        if self.tail_cap == 0 || data.is_empty() {
            return;
        }
        if data.len() >= self.tail_cap {
            self.tail.clear();
            self.tail.extend(&data[data.len() - self.tail_cap..]);
            return;
        }
        let excess = (self.tail.len() + data.len()).saturating_sub(self.tail_cap);
        if excess > 0 {
            self.tail.drain(..excess);
        }
        self.tail.extend(data);
    }

    fn open_spill_and_flush_head(&mut self) {
        if self.spill_failed || self.spill_file.is_some() {
            return;
        }
        let Some(path) = &self.spill_path else {
            return;
        };
        let created = (|| -> io::Result<File> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(path)?;
            Ok(file)
        })();
        match created {
            Ok(file) => {
                self.spill_file = Some(file);
                let head_copy = self.head.clone();
                self.write_spill(&head_copy);
            }
            Err(_) => {
                self.spill_failed = true;
            }
        }
    }

    fn write_spill(&mut self, data: &[u8]) {
        if self.spill_failed || self.spill_bytes >= SPILL_LIMIT_BYTES {
            return;
        }
        let Some(file) = self.spill_file.as_mut() else {
            return;
        };
        let room = (SPILL_LIMIT_BYTES - self.spill_bytes).min(data.len());
        if room == 0 {
            return;
        }
        if file.write_all(&data[..room]).is_ok() {
            self.spill_bytes += room;
        } else {
            self.spill_failed = true;
            self.spill_file = None;
        }
    }

    fn finish(mut self) -> (String, bool) {
        if !self.truncated {
            return (String::from_utf8_lossy(&self.head).into_owned(), false);
        }
        // Flush and close the spill file before reporting its path.
        if let Some(mut file) = self.spill_file.take() {
            let _ = file.flush();
        }
        let head_str = String::from_utf8_lossy(&self.head);
        let tail_bytes: Vec<u8> = self.tail.into_iter().collect();
        let tail_str = String::from_utf8_lossy(&tail_bytes);
        let omitted = self
            .total_bytes
            .saturating_sub(self.head.len() + tail_bytes.len());
        let marker = match (&self.spill_path, !self.spill_failed && self.spill_bytes > 0) {
            (Some(path), true) => {
                let capped = if self.total_bytes > self.spill_bytes {
                    format!("first {} of {} bytes", self.spill_bytes, self.total_bytes)
                } else {
                    format!("{} bytes", self.spill_bytes)
                };
                format!(
                    "\n... [truncated: {omitted} of {} bytes omitted; full output ({capped}) saved to {}] ...\n",
                    self.total_bytes,
                    path.display()
                )
            }
            _ => format!(
                "\n... [truncated: {omitted} of {} bytes omitted] ...\n",
                self.total_bytes
            ),
        };
        (format!("{head_str}{marker}{tail_str}"), true)
    }
}

fn kill_group(group: Pid) {
    // Failure only means that the whole group has already exited.
    let _ = rustix::process::kill_process_group(group, Signal::KILL);
}

/// Cleanup finds this process's children in /proc, which must therefore show
/// this process's PID namespace.
fn proc_shows_this_process() -> Result<()> {
    let stat = fs::read("/proc/self/stat")?;
    let shown = std::str::from_utf8(stat.split(|&b| b == b' ').next().unwrap_or_default())
        .ok()
        .and_then(|pid| pid.parse::<i32>().ok());
    if shown != Some(rustix::process::getpid().as_raw_nonzero().get()) {
        return Err(
            "/proc does not show this process's PID namespace, so in-place cleanup could not find its processes"
                .into(),
        );
    }
    Ok(())
}

/// The state and parent PID in a /proc/PID/stat line. The command name may
/// contain spaces and parentheses, so fields count from the last ')'.
fn parse_stat(stat: &[u8]) -> Option<(u8, i32)> {
    let rest = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
    let mut fields = rest.split(|&b| b == b' ').filter(|field| !field.is_empty());
    let state = *fields.next()?.first()?;
    let parent = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    Some((state, parent))
}

/// This process's children in /proc, except `skip`: kill them if asked, and
/// reap any that have exited. Returns how many remain.
fn sweep(skip: &[i32], kill: bool) -> io::Result<usize> {
    let me = rustix::process::getpid().as_raw_nonzero().get();
    let mut remaining = 0;
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| !skip.contains(pid))
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        // A process can exit between the listing and this read.
        let Some((_, parent)) = fs::read(entry.path().join("stat"))
            .ok()
            .and_then(|stat| parse_stat(&stat))
        else {
            continue;
        };
        if parent != me {
            continue;
        }
        // An unreaped child keeps its PID, so these signals can't reach a
        // reused one. Only this controller reaps children it didn't start.
        if kill {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
        }
        if !matches!(
            rustix::process::waitpid(Some(pid), WaitOptions::NOHANG),
            Ok(Some(_))
        ) {
            remaining += 1;
        }
    }
    Ok(remaining)
}

/// Whether bytes read from a file look like text, as the Docker bridge decides.
fn text_sample(data: &[u8], starts_mid_file: bool, at_end: bool) -> bool {
    // A byte-offset read may begin in the middle of a UTF-8 character.
    let skipped = if starts_mid_file {
        data.iter()
            .take(3)
            .take_while(|byte| (0x80..=0xBF).contains(*byte))
            .count()
    } else {
        0
    };
    let data = &data[skipped..];
    if data
        .iter()
        .any(|&byte| (byte < 32 && !b"\t\n\r\x0c".contains(&byte)) || byte == 127)
    {
        return false;
    }
    // A bounded sample may also end in the middle of a character, but at the
    // end of the file an incomplete character is invalid.
    match std::str::from_utf8(data) {
        Ok(_) => true,
        Err(error) => !at_end && error.error_len().is_none(),
    }
}

/// Opening a FIFO would otherwise wait for its other end.
fn nonblocking() -> i32 {
    rustix::fs::OFlags::NONBLOCK.bits() as i32
}

fn read_file(root: &Path, arguments: &Value) -> Result<ToolReply> {
    let path = root.join(arguments["path"].as_str().ok_or("path must be a string")?);
    let offset = arguments["offset_bytes"].as_u64().unwrap_or(0);
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(nonblocking())
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let info = file.metadata()?;
    if !info.is_file() {
        return Err("read_file requires a regular file".into());
    }
    // Inspect the header even for offset reads, including reads past the end.
    let mut prefix = vec![];
    (&mut file).take(4096).read_to_end(&mut prefix)?;
    let start = offset.saturating_sub(3);
    file.seek(SeekFrom::Start(start))?;
    let mut sample = vec![];
    file.take(offset - start + u64::from(OUTPUT_BYTES) + 1)
        .read_to_end(&mut sample)?;
    if !text_sample(&prefix, false, prefix.len() as u64 >= info.len())
        || !text_sample(
            &sample,
            start > 0,
            start + sample.len() as u64 >= info.len(),
        )
    {
        return Ok(ToolReply::Error {
            error: BINARY.into(),
            size_bytes: Some(info.len()),
        });
    }
    let data = sample.get((offset - start) as usize..).unwrap_or_default();
    let shown = data.len().min(OUTPUT_BYTES as usize);
    Ok(ToolReply::Read {
        content: String::from_utf8_lossy(&data[..shown]).into_owned(),
        offset_bytes: offset,
        truncated: data.len() > shown,
    })
}

fn write_file(root: &Path, arguments: &Value) -> Result<ToolReply> {
    let content = arguments["content"]
        .as_str()
        .ok_or("content must be a string")?;
    if content.len() > WRITE_BYTES {
        return Err(format!("write_file is limited to {WRITE_BYTES} UTF-8 bytes per call").into());
    }
    let path = contained(
        root,
        Path::new(arguments["path"].as_str().ok_or("path must be a string")?),
    )?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Resolve again after creating directories, so that a link can't redirect
    // the write outside the checkout.
    let path = contained(root, &path)?;
    let mut options = OpenOptions::new();
    options.write(true).create(true).custom_flags(nonblocking());
    if arguments["append"].as_bool().unwrap_or(false) {
        options.append(true);
    } else {
        options.truncate(true);
    }
    let mut file = options
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !file.metadata()?.is_file() {
        return Err("write_file requires a regular file".into());
    }
    file.write_all(content.as_bytes())?;
    Ok(ToolReply::Write {
        path: path.display().to_string(),
        bytes_written: content.len() as u64,
    })
}

/// Where a tool may write or start a command: `value`, relative to the
/// checkout, resolved and required to be inside it.
fn contained(root: &Path, value: &Path) -> Result<PathBuf> {
    let path = resolve(&root.join(value))?;
    if !path.starts_with(root) {
        return Err(format!(
            "writable paths and working directories must be inside the project checkout {}",
            root.display()
        )
        .into());
    }
    Ok(path)
}

/// `path` resolved as realpath(3) would, except that it need not exist: links
/// are followed, `..` applies to what they resolve to, and a missing tail is
/// kept as written.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    enum Part {
        Root,
        Up,
        Name(OsString),
    }
    fn parts(path: &Path) -> Vec<Part> {
        path.components()
            .filter_map(|component| match component {
                Component::RootDir => Some(Part::Root),
                Component::ParentDir => Some(Part::Up),
                Component::Normal(name) => Some(Part::Name(name.to_owned())),
                Component::CurDir | Component::Prefix(_) => None,
            })
            .rev()
            .collect()
    }
    let mut resolved = PathBuf::from("/");
    let mut pending = parts(path);
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match part {
            Part::Root => resolved = PathBuf::from("/"),
            Part::Up => {
                resolved.pop();
            }
            Part::Name(name) => {
                let next = resolved.join(name);
                if fs::symlink_metadata(&next).is_ok_and(|info| info.file_type().is_symlink()) {
                    links += 1;
                    if links > 40 {
                        return Err(io::Error::other("too many levels of symbolic links"));
                    }
                    pending.extend(parts(&fs::read_link(&next)?));
                } else {
                    resolved = next;
                }
            }
        }
    }
    Ok(resolved)
}

pub struct ProjectEffects<E> {
    pub inner: E,
    pub workspace: Workspace,
}
#[async_trait]
impl<E: Effects> Effects for ProjectEffects<E> {
    async fn execute(
        &mut self,
        effect: &Effect,
        deadline: Instant,
        cancel: CancellationToken,
        chunks: mpsc::Sender<Value>,
    ) -> Outcome {
        match &effect.kind {
            EffectKind::StartWorkspace => match self.workspace.start().await {
                Ok(()) => Outcome::WorkspaceStarted,
                Err(error) => Outcome::Failed(error.to_string()),
            },
            EffectKind::Tool(request) => match self.workspace.tool(request, deadline, cancel).await
            {
                Ok(value) => Outcome::Tool(value),
                Err(error) => Outcome::Failed(error.to_string()),
            },
            EffectKind::Model(_) => self.inner.execute(effect, deadline, cancel, chunks).await,
            EffectKind::Cleanup => Outcome::Cleaned(self.cleanup(deadline).await),
            _ => Outcome::Failed("effect unsupported by in-place project tools".into()),
        }
    }
    async fn cleanup(&mut self, deadline: Instant) -> Vec<String> {
        let mut residuals = self.workspace.release(deadline).await;
        residuals.extend(self.inner.cleanup(deadline).await);
        residuals
    }
}

// These tests start no processes: commands run only in the real task binary,
// whose cleanup may stop any child of its own process.
#[cfg(test)]
mod tests {
    use super::*;
    use playtime_local::Token;

    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "playtime-inplace-{}",
                Token::generate().unwrap().expose()
            ));
            PrivateDirectory::open(&path, true).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stat_lines_are_read_after_the_command_name() {
        assert_eq!(parse_stat(b"42 (a) b (c)) Z 7 42 42 0 -1"), Some((b'Z', 7)));
        assert_eq!(parse_stat(b"42 (sleep) S 1 42"), Some((b'S', 1)));
        assert_eq!(parse_stat(b"42 (truncated"), None);
    }

    #[test]
    fn text_samples_follow_the_docker_bridge() {
        assert!(text_sample("plain\ttext\n".as_bytes(), false, true));
        assert!(!text_sample(b"\x00binary", false, true));
        assert!(!text_sample(b"del\x7f", false, true));
        // A sample may start or stop inside a character, but not at the end.
        let snowman = "\u{2603}".as_bytes();
        assert!(text_sample(&snowman[1..], true, true));
        assert!(!text_sample(&snowman[1..], false, true));
        assert!(text_sample(&snowman[..2], false, false));
        assert!(!text_sample(&snowman[..2], false, true));
        assert!(!text_sample(b"\xff", false, false));
    }

    #[test]
    fn paths_resolve_links_before_parents_and_stay_in_the_checkout() {
        let root = Root::new();
        let checkout = root.0.join("checkout");
        fs::create_dir_all(checkout.join("src")).unwrap();
        std::os::unix::fs::symlink(&root.0, checkout.join("out")).unwrap();
        std::os::unix::fs::symlink("src", checkout.join("inside")).unwrap();
        assert_eq!(
            contained(&checkout, Path::new("inside/../new/file.rs")).unwrap(),
            checkout.join("new/file.rs")
        );
        assert_eq!(
            contained(&checkout, Path::new("missing/../src/./lib.rs")).unwrap(),
            checkout.join("src/lib.rs")
        );
        assert_eq!(contained(&checkout, Path::new(".")).unwrap(), checkout);
        for outside in ["out/x", "out/checkout/../x", "../x", "/tmp"] {
            assert!(
                contained(&checkout, Path::new(outside)).is_err(),
                "{outside}"
            );
        }
        // `out/..` is the parent of the link's target, not of the link.
        assert!(contained(&checkout, Path::new("out/../checkout/src")).is_err());
        std::os::unix::fs::symlink("loop", checkout.join("loop")).unwrap();
        assert!(contained(&checkout, Path::new("loop/x")).is_err());
    }

    #[test]
    fn file_tools_keep_the_docker_bridge_results() {
        let root = Root::new();
        let write = |arguments: Value| write_file(&root.0, &arguments);
        let reply = write(json!({"path":"a/b.txt","content":"h\u{e9}llo"})).unwrap();
        assert_eq!(
            serde_json::to_value(reply).unwrap(),
            json!({"path":root.0.join("a/b.txt"),"bytes_written":6})
        );
        write(json!({"path":"a/b.txt","content":"!","append":true})).unwrap();
        let read = |arguments: Value| {
            serde_json::to_value(read_file(&root.0, &arguments).unwrap()).unwrap()
        };
        assert_eq!(
            read(json!({"path":"a/b.txt"})),
            json!({"content":"h\u{e9}llo!","offset_bytes":0,"truncated":false})
        );
        // Mid-character offsets are text too.
        assert_eq!(
            read(json!({"path":root.0.join("a/b.txt"),"offset_bytes":2}))["content"],
            "\u{fffd}llo!"
        );
        assert!(write(json!({"path":"x","content":"x".repeat(WRITE_BYTES + 1)})).is_err());
        assert!(write(json!({"path":"../escape","content":"x"})).is_err());
        fs::write(root.0.join("binary"), b"\x00\x01").unwrap();
        assert_eq!(
            read(json!({"path":"binary"})),
            json!({"error":BINARY,"size_bytes":2})
        );
        fs::write(root.0.join("long"), "x".repeat(OUTPUT_BYTES as usize + 1)).unwrap();
        let long = read(json!({"path":"long"}));
        assert_eq!(long["truncated"], true);
        assert_eq!(
            long["content"].as_str().unwrap().len(),
            OUTPUT_BYTES as usize
        );
        assert!(read_file(&root.0, &json!({"path":"a"})).is_err());
        assert!(read_file(&root.0, &json!({"path":"missing"})).is_err());
    }

    #[test]
    fn admission_binds_the_environment_and_refuses_records_inside_the_checkout() {
        let root = Root::new();
        let (checkout, state) = (root.0.join("checkout"), root.0.join("state"));
        fs::create_dir(&checkout).unwrap();
        PrivateDirectory::open(&state, true).unwrap();
        for identity in [String::new(), "a\nb".into(), "x".repeat(257)] {
            assert!(Workspace::open(&checkout, &state, &[], &identity).is_err());
        }
        assert!(Workspace::open(&checkout, &state, &[checkout.join(".")], "env").is_err());
        let workspace = Workspace::open(&checkout, &state, &[], "image@sha256:1").unwrap();
        let binding = workspace.binding();
        assert_eq!(binding["capability"], CAPABILITY);
        assert_eq!(binding["environment"], "image@sha256:1");
        assert_eq!(binding["workspace"], json!(checkout));
        assert!(workspace.inventory().contains("There is no sandbox"));
        // The lease is exclusive, and an existing fence refuses admission.
        assert!(Workspace::open(&checkout, &state, &[], "env").is_err());
        drop(workspace);
        let metadata = fs::metadata(&checkout).unwrap();
        let project = state.join(format!("project-{}-{}", metadata.dev(), metadata.ino()));
        PrivateDirectory::open(&project, false)
            .unwrap()
            .write_new("active", b"{}")
            .unwrap();
        let refused = Workspace::open(&checkout, &state, &[], "env")
            .err()
            .unwrap();
        assert!(
            refused.to_string().contains("no automatic recovery"),
            "unexpected refusal: {refused}"
        );
    }

    #[tokio::test]
    async fn helper_mode_allows_concurrent_shared_leases_and_confines_writes_to_scratch() {
        let root = Root::new();
        let checkout = root.0.join("checkout");
        let scratch1 = root.0.join("scratch-1");
        let scratch2 = root.0.join("scratch-2");
        let state = root.0.join("state");
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(&scratch1).unwrap();
        fs::create_dir(&scratch2).unwrap();
        PrivateDirectory::open(&state, true).unwrap();
        fs::write(checkout.join("README.md"), "hello checkout\n").unwrap();

        // Scratch overlapping checkout or state is refused.
        assert!(Workspace::open_helper(&checkout, &checkout, &state, &[], "env").is_err());
        assert!(Workspace::open_helper(&checkout, &state, &state, &[], "env").is_err());

        // Two concurrent helper/readonly workspaces succeed on the same state dir,
        // while an exclusive editing workspace is blocked.
        let mut h1 = Workspace::open_helper(&checkout, &scratch1, &state, &[], "env").unwrap();
        let h2 = Workspace::open_helper(&checkout, &scratch2, &state, &[], "env").unwrap();
        let ro = Workspace::open_readonly(&checkout, &state, &[], "env").unwrap();
        assert!(Workspace::open(&checkout, &state, &[], "env").is_err());
        assert_eq!(h1.scratch(), Some(scratch1.as_path()));
        assert_eq!(h1.binding()["scratch"], json!(scratch1));
        assert!(h1.inventory().contains("READ-ONLY"));

        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();
        // write_file writes strictly inside scratch1; relative paths resolve in scratch1.
        let wrote = h1
            .tool(
                &ToolRequest {
                    name: "write_file".into(),
                    arguments: json!({"path": "probe/out.txt", "content": "ok"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
            .unwrap();
        assert_eq!(wrote["bytes_written"], 2);
        assert_eq!(
            fs::read_to_string(scratch1.join("probe/out.txt")).unwrap(),
            "ok"
        );
        assert!(!checkout.join("probe/out.txt").exists());

        // Attempting to write into checkout is denied.
        let denied = h1
            .tool(
                &ToolRequest {
                    name: "write_file".into(),
                    arguments: json!({"path": checkout.join("hacked.txt"), "content": "no"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(denied.get("error").is_some(), "expected error: {denied}");
        assert!(!checkout.join("hacked.txt").exists());

        // read_file reads from checkout by relative path and from scratch by absolute path.
        let from_checkout = h1
            .tool(
                &ToolRequest {
                    name: "read_file".into(),
                    arguments: json!({"path": "README.md"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
            .unwrap();
        assert_eq!(from_checkout["content"], "hello checkout\n");
        let from_scratch = h1
            .tool(
                &ToolRequest {
                    name: "read_file".into(),
                    arguments: json!({"path": scratch1.join("probe/out.txt")}),
                },
                deadline,
                cancel,
            )
            .await
            .unwrap();
        assert_eq!(from_scratch["content"], "ok");

        // After all shared leases drop, an exclusive writer succeeds unless a stale
        // active-ro-* fence was left behind.
        drop(h1);
        drop(h2);
        drop(ro);
        let metadata = fs::metadata(&checkout).unwrap();
        let project = state.join(format!("project-{}-{}", metadata.dev(), metadata.ino()));
        PrivateDirectory::open(&project, false)
            .unwrap()
            .write_new("active-ro-deadbeef", b"{}")
            .unwrap();
        assert!(Workspace::open(&checkout, &state, &[], "env").is_err());
    }

    #[tokio::test]
    async fn helper_exec_preserves_head_tail_and_spills_full_output_when_truncated() {
        let root = Root::new();
        let checkout = root.0.join("checkout");
        let scratch = root.0.join("scratch");
        let state = root.0.join("state");
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(&scratch).unwrap();
        PrivateDirectory::open(&state, true).unwrap();

        let mut helper = Workspace::open_helper(&checkout, &scratch, &state, &[], "env").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();

        // Short output stays verbatim with zero spill files created.
        let short = helper
            .tool(
                &ToolRequest {
                    name: "exec".into(),
                    arguments: json!({"command": "printf 'short-ok\\n'"}),
                },
                deadline,
                cancel.clone(),
            )
            .await
            .unwrap();
        assert_eq!(short["output_truncated"], false);
        assert_eq!(short["stdout"], "short-ok\n");
        assert!(!scratch.join(".playtime-tool-outputs").exists());

        // Large output (> 8 KiB helper cap) keeps both head and tail markers
        // and spills the complete untruncated stream to scratch.
        let long = helper
            .tool(
                &ToolRequest {
                    name: "exec".into(),
                    arguments: json!({
                        "command": "python3 -c \"print('HEAD_MARKER'); print('M' * 20000); print('TAIL_MARKER')\""
                    }),
                },
                deadline,
                cancel.clone(),
            )
            .await
            .unwrap();
        assert_eq!(long["output_truncated"], true);
        let stdout = long["stdout"].as_str().unwrap();
        assert!(stdout.contains("HEAD_MARKER"), "missing head: {stdout}");
        assert!(stdout.contains("TAIL_MARKER"), "missing tail: {stdout}");
        assert!(
            stdout.contains("truncated:"),
            "missing omission marker: {stdout}"
        );
        assert!(
            stdout.len() < HELPER_EXEC_OUTPUT_BYTES + 512,
            "inline output should stay bounded near 8 KiB, got {} bytes",
            stdout.len()
        );
        let spill = scratch.join(".playtime-tool-outputs/exec-002-stdout.log");
        assert!(
            spill.is_file(),
            "expected spill file at {}",
            spill.display()
        );
        let spilled = fs::read_to_string(&spill).unwrap();
        assert!(spilled.len() > 20000);
        assert!(spilled.contains("HEAD_MARKER"));
        assert!(spilled.contains("TAIL_MARKER"));

        // Spilled file is readable via read_file inside scratch.
        let read_back = helper
            .tool(
                &ToolRequest {
                    name: "read_file".into(),
                    arguments: json!({"path": spill.display().to_string()}),
                },
                deadline,
                cancel,
            )
            .await
            .unwrap();
        assert!(
            read_back["content"]
                .as_str()
                .unwrap()
                .starts_with("HEAD_MARKER")
        );
    }
}
