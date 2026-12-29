//! Dedicated per-session process-tree supervisor for Space Wars interactive
//! stage sessions (`engine-client --stage-session`).
//!
//! Runs as a single-threaded process with zero unrelated children, enables
//! Linux `PR_SET_CHILD_SUBREAPER` strictly on itself, spawns the single
//! `engine-client` child with inherited stdio, and guarantees exclusive
//! kernel-verified teardown:
//!
//! - Preflights non-ignored `SIGCHLD`, `PR_SET_CHILD_SUBREAPER`, `pidfd_open`,
//!   and `waitid(P_PIDFD, WEXITED | WNOHANG | WNOWAIT)` BEFORE spawning the
//!   child process.
//! - Every single `SIGKILL` — including the leader — goes through one gate:
//!   `waitid(WaitId::PidFd(fd), EXITED | NOHANG | NOWAIT)` must return
//!   `Ok(None)` (kernel proof that this pinned `pidfd` is a live, unreaped
//!   direct child of this single-threaded supervisor, independent of `/proc`
//!   PID namespaces). Zero raw `kill(pid)`, zero `kill_process_group`, and
//!   zero `Child::kill()` fallbacks exist anywhere in this binary.
//! - `/proc` is strictly untrusted candidate-PID discovery only; ownership is
//!   authorized exclusively by `waitid(P_PIDFD)`.
//! - Reaping uses `rustix::process::wait(WaitOptions::NOHANG)` (`waitpid(-1)`),
//!   covering all process groups and sessions. Teardown confirms completion
//!   only when `wait(NOHANG)` returns `Err(Errno::CHILD)` (`ECHILD`).
//! - Immediately after spawning the child, the supervisor redirects its own
//!   stdin/stdout to `/dev/null` so parent stdout EOF tracks only the child
//!   tree and never receives stray bytes from the supervisor.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match linux::run() {
        linux::RunOutcome::Confirmed => std::process::ExitCode::SUCCESS,
        linux::RunOutcome::Unconfirmed => std::process::ExitCode::from(1),
        linux::RunOutcome::PostSpawnError(err) => {
            eprintln!("playtime-stage-supervisor: {err}");
            std::process::ExitCode::from(2)
        }
        linux::RunOutcome::PreSpawnError(err) => {
            eprintln!("playtime-stage-supervisor: {err}");
            std::process::ExitCode::from(3)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("playtime-stage-supervisor requires Linux subreaper and pidfd support");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod linux {
    use rustix::{
        event::{PollFd, PollFlags, poll},
        fd::{AsFd, BorrowedFd, OwnedFd},
        io::Errno,
        process::{
            Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, WaitOptions, getpid, pidfd_open,
            pidfd_send_signal, set_child_subreaper, wait, waitid,
        },
        stdio::{dup2_stdin, dup2_stdout},
    };
    use std::{
        env,
        ffi::OsString,
        fs,
        io::{self, Read, Write},
        os::unix::net::UnixStream,
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    /// Linux `SIGCHLD` signal number (17 on x86_64/aarch64/riscv64/arm).
    const LINUX_SIGCHLD_BIT: u64 = 1u64 << (17 - 1);

    struct Args {
        control_sock: PathBuf,
        tmp_dir: PathBuf,
        program: OsString,
        program_args: Vec<OsString>,
    }

    fn parse_args() -> Result<Args, String> {
        let mut iter = env::args_os().skip(1);
        let mut control_sock: Option<PathBuf> = None;
        let mut tmp_dir: Option<PathBuf> = None;
        let mut program: Option<OsString> = None;
        let mut program_args = Vec::new();

        while let Some(arg) = iter.next() {
            if arg == "--" {
                program = iter.next();
                program_args.extend(iter);
                break;
            } else if arg == "--control-sock" {
                control_sock = iter.next().map(PathBuf::from);
            } else if arg == "--tmp-dir" {
                tmp_dir = iter.next().map(PathBuf::from);
            } else {
                return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
            }
        }

        let control_sock = control_sock.ok_or("missing --control-sock <path>")?;
        let tmp_dir = tmp_dir.ok_or("missing --tmp-dir <dir>")?;
        let program = program.ok_or("missing child command after `--`")?;
        Ok(Args {
            control_sock,
            tmp_dir,
            program,
            program_args,
        })
    }

    /// Parse `(state, ppid)` from a Linux `/proc/<pid>/stat` payload.
    /// Command names may contain spaces and `)`, so fields count from the last `)`.
    pub(super) fn parse_stat_state_ppid(stat: &[u8]) -> Option<(u8, i32)> {
        let rest = &stat[stat.iter().rposition(|&b| b == b')')? + 1..];
        let mut fields = rest.split(|&b| b == b' ').filter(|f| !f.is_empty());
        let state = *fields.next()?.first()?;
        let ppid = std::str::from_utf8(fields.next()?)
            .ok()?
            .parse::<i32>()
            .ok()?;
        Some((state, ppid))
    }

    /// Parse `SigIgn:` hex bitmask from `/proc/self/status`.
    pub(super) fn parse_sig_ign_mask(status_text: &str) -> Option<u64> {
        for line in status_text.lines() {
            if let Some(rest) = line.strip_prefix("SigIgn:") {
                return u64::from_str_radix(rest.trim(), 16).ok();
            }
        }
        None
    }

    pub(super) fn sigchld_is_ignored(status_text: &str) -> Result<bool, String> {
        let mask = parse_sig_ign_mask(status_text)
            .ok_or("failed parsing SigIgn bitmask from /proc/self/status")?;
        Ok((mask & LINUX_SIGCHLD_BIT) != 0)
    }

    fn preflight_kernel_and_signals(me_pid: Pid) -> Result<(), String> {
        let status_text = fs::read_to_string("/proc/self/status")
            .map_err(|e| format!("failed reading /proc/self/status: {e}"))?;
        if sigchld_is_ignored(&status_text)? {
            return Err(
                "refusing to run stage supervisor while SIGCHLD is ignored (SIG_IGN)".into(),
            );
        }

        // Fail closed if subreaper ownership cannot be established.
        set_child_subreaper(Some(me_pid))
            .map_err(|e| format!("set_child_subreaper failed: {e}"))?;

        // Preflight BOTH `pidfd_open` AND `waitid(P_PIDFD, EXITED | NOHANG | NOWAIT)`
        // BEFORE spawning any child. On self, the kernel must reject with ECHILD
        // (confirming P_PIDFD support rather than ENOSYS/EINVAL).
        let self_pidfd = pidfd_open(me_pid, PidfdFlags::empty())
            .map_err(|e| format!("kernel pidfd_open preflight failed: {e}"))?;
        match waitid(
            WaitId::PidFd(self_pidfd.as_fd()),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Err(Errno::CHILD) => Ok(()),
            Err(err) => Err(format!("kernel waitid(P_PIDFD) preflight failed: {err}")),
            Ok(_) => Err("unexpected waitid(P_PIDFD) success on self PID".into()),
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ChildOwnership {
        Live,
        Exited,
        NotOwned,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum WaitStep {
        Reaped { pid: i32, exit_code: Option<i32> },
        StillRunning,
        NoChildren,
    }

    /// Injectable OS operations for teardown so the signaling & reaping state
    /// machine can be exhaustively verified in inert unit tests with zero real
    /// signals or subprocesses.
    pub(super) trait SupervisorOps {
        type Handle;

        fn wait_any_nohang(&mut self) -> Result<WaitStep, String>;
        fn list_candidate_pids(&mut self) -> Result<Vec<i32>, String>;
        fn open_handle(&mut self, pid: i32) -> Option<Self::Handle>;
        fn verify_direct_child(&mut self, handle: &Self::Handle) -> ChildOwnership;
        fn send_kill(&mut self, handle: &Self::Handle);
        fn sleep_poll_interval(&mut self);
    }

    struct RealLinuxOps {
        me: i32,
    }

    fn verify_pidfd_is_direct_child(pidfd: BorrowedFd<'_>) -> ChildOwnership {
        match waitid(
            WaitId::PidFd(pidfd),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(None) => ChildOwnership::Live,
            Ok(Some(_)) => ChildOwnership::Exited,
            Err(Errno::CHILD) | Err(_) => ChildOwnership::NotOwned,
        }
    }

    /// Strictly untrusted candidate discovery: lists numeric PIDs from `/proc`
    /// whose reported `ppid == me` (and non-zombie state). Every returned PID
    /// MUST subsequently pass `waitid(WaitId::PidFd, EXITED | NOHANG | NOWAIT)`
    /// in the kernel before any signal is allowed.
    fn list_candidate_direct_children(me: i32) -> Result<Vec<i32>, String> {
        let mut candidates = Vec::new();
        let entries = fs::read_dir("/proc").map_err(|e| format!("failed reading /proc: {e}"))?;
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
                .filter(|&p| p > 0 && p != me)
            else {
                continue;
            };
            let Ok(stat) = fs::read(entry.path().join("stat")) else {
                continue;
            };
            if let Some((state, ppid)) = parse_stat_state_ppid(&stat)
                && ppid == me
                && state != b'Z'
            {
                candidates.push(pid);
            }
        }
        Ok(candidates)
    }

    impl SupervisorOps for RealLinuxOps {
        type Handle = OwnedFd;

        fn wait_any_nohang(&mut self) -> Result<WaitStep, String> {
            loop {
                // `rustix::process::wait` invokes `waitpid(-1, WNOHANG)`,
                // reaping children across ALL process groups and sessions.
                match wait(WaitOptions::NOHANG) {
                    Ok(Some((reaped_pid, status))) => {
                        return Ok(WaitStep::Reaped {
                            pid: reaped_pid.as_raw_nonzero().get(),
                            exit_code: status.exit_status(),
                        });
                    }
                    Ok(None) => return Ok(WaitStep::StillRunning),
                    Err(Errno::INTR) => continue,
                    Err(Errno::CHILD) => return Ok(WaitStep::NoChildren),
                    Err(err) => return Err(format!("wait(NOHANG) failed during teardown: {err}")),
                }
            }
        }

        fn list_candidate_pids(&mut self) -> Result<Vec<i32>, String> {
            list_candidate_direct_children(self.me)
        }

        fn open_handle(&mut self, pid: i32) -> Option<Self::Handle> {
            let raw = Pid::from_raw(pid)?;
            pidfd_open(raw, PidfdFlags::empty()).ok()
        }

        fn verify_direct_child(&mut self, handle: &Self::Handle) -> ChildOwnership {
            verify_pidfd_is_direct_child(handle.as_fd())
        }

        fn send_kill(&mut self, handle: &Self::Handle) {
            let _ = pidfd_send_signal(handle, Signal::KILL);
        }

        fn sleep_poll_interval(&mut self) {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Universal kernel-verified signaling & reaping loop.
    ///
    /// - Signals `leader_handle` (if supplied) ONLY after `verify_direct_child`
    ///   returns `LiveDirectChild`.
    /// - Loops `wait(-1, WNOHANG)` until `NoChildren` (`ECHILD`), proving zero
    ///   direct children or adopted descendants exist in ANY process group or
    ///   session.
    /// - Signals discovered `/proc` candidates ONLY after pinning a handle AND
    ///   verifying `verify_direct_child == LiveDirectChild`.
    pub(super) fn kill_and_reap_loop<O: SupervisorOps>(
        ops: &mut O,
        leader_pid: Option<i32>,
        leader_handle: Option<&O::Handle>,
        leader_exit_code: &mut Option<i32>,
        deadline: Instant,
    ) -> Result<bool, String> {
        if let Some(handle) = leader_handle
            && ops.verify_direct_child(handle) == ChildOwnership::Live
        {
            ops.send_kill(handle);
        }

        loop {
            loop {
                match ops.wait_any_nohang()? {
                    WaitStep::Reaped { pid, exit_code } => {
                        if leader_pid == Some(pid) && leader_exit_code.is_none() {
                            *leader_exit_code = exit_code;
                        }
                        continue;
                    }
                    WaitStep::StillRunning => break,
                    WaitStep::NoChildren => return Ok(true),
                }
            }

            // At least one direct child of this single-threaded supervisor is
            // still alive. Enumerate candidates, pin via pidfd, and verify
            // direct-child ownership in the kernel BEFORE signaling.
            let candidates = ops.list_candidate_pids()?;
            for cid in candidates {
                let Some(handle) = ops.open_handle(cid) else {
                    continue;
                };
                if ops.verify_direct_child(&handle) == ChildOwnership::Live {
                    ops.send_kill(&handle);
                }
            }

            if Instant::now() >= deadline {
                return Ok(false);
            }
            ops.sleep_poll_interval();
        }
    }

    enum ControlCmd {
        Graceful,
        Terminate,
        Disconnected,
    }

    fn read_control_command(stream: &mut UnixStream) -> ControlCmd {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let mut buf = [0u8; 256];
        let mut filled = 0usize;
        while filled < buf.len() {
            match stream.read(&mut buf[filled..filled + 1]) {
                Ok(0) => {
                    if filled == 0 {
                        return ControlCmd::Disconnected;
                    }
                    break;
                }
                Ok(_) => {
                    if buf[filled] == b'\n' {
                        break;
                    }
                    filled += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    if filled == 0 {
                        return ControlCmd::Disconnected;
                    }
                    break;
                }
            }
        }
        let line = std::str::from_utf8(&buf[..filled]).unwrap_or("").trim();
        match line {
            "graceful" => ControlCmd::Graceful,
            "terminate" => ControlCmd::Terminate,
            _ => ControlCmd::Terminate,
        }
    }

    /// Writes a complete newline-terminated JSON event in a single write call.
    fn send_event(stream: &mut UnixStream, json_line: &str) -> bool {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let mut framed = String::with_capacity(json_line.len() + 1);
        framed.push_str(json_line);
        framed.push('\n');
        stream.write_all(framed.as_bytes()).is_ok() && stream.flush().is_ok()
    }

    fn cleanup_owned_temp_paths(tmp_dir: &Path, control_sock: &Path) {
        if fs::symlink_metadata(tmp_dir).is_ok_and(|m| m.file_type().is_dir()) {
            let _ = fs::remove_dir_all(tmp_dir);
        }
        let _ = fs::remove_file(control_sock);
        if let Some(session_root) = tmp_dir.parent() {
            let _ = fs::remove_dir(session_root);
        }
    }

    fn redirect_own_stdin_stdout_to_devnull() {
        if let Ok(devnull) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")
        {
            let _ = dup2_stdin(&devnull);
            let _ = dup2_stdout(&devnull);
        }
    }

    /// Reaps `leader` via `wait(-1, WNOHANG)` / `wait_any_nohang` without ever
    /// invoking `std::process::Child::kill()` (which has a raw numeric fallback).
    fn try_reap_any(ops: &mut RealLinuxOps, leader_pid: i32, leader_exit_code: &mut Option<i32>) {
        while let Ok(WaitStep::Reaped { pid, exit_code }) = ops.wait_any_nohang() {
            if pid == leader_pid && leader_exit_code.is_none() {
                *leader_exit_code = exit_code;
            }
        }
    }

    /// Distinct supervisor outcomes so the parent can tell apart confirmed
    /// post-spawn `ECHILD` cleanup (exit 0), unconfirmed teardown (exit 1),
    /// post-spawn failure (exit 2), and clean pre-spawn failure where zero
    /// child process was ever created (exit 3).
    pub(super) enum RunOutcome {
        Confirmed,
        Unconfirmed,
        PostSpawnError(String),
        PreSpawnError(String),
    }

    pub(super) fn run() -> RunOutcome {
        let args = match parse_args() {
            Ok(a) => a,
            Err(e) => return RunOutcome::PreSpawnError(e),
        };
        let me_pid = getpid();
        let me = me_pid.as_raw_nonzero().get();
        if let Err(e) = preflight_kernel_and_signals(me_pid) {
            return RunOutcome::PreSpawnError(e);
        }

        let mut control = match UnixStream::connect(&args.control_sock) {
            Ok(s) => s,
            Err(e) => {
                return RunOutcome::PreSpawnError(format!(
                    "failed connecting to control socket {}: {e}",
                    args.control_sock.display()
                ));
            }
        };

        let mut cmd = Command::new(&args.program);
        cmd.args(&args.program_args)
            .env("TMPDIR", &args.tmp_dir)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        let child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!(
                    "{{\"event\":\"spawn_error\",\"error\":{}}}",
                    serde_json::to_string(&format!(
                        "failed spawning {}: {e}",
                        args.program.to_string_lossy()
                    ))
                    .unwrap_or_else(|_| "\"spawn failed\"".into())
                );
                let _ = send_event(&mut control, &msg);
                return RunOutcome::PreSpawnError(format!("failed spawning child: {e}"));
            }
        };

        // Release supervisor's own copies of stdin/stdout pipes immediately so
        // parent stdout EOF tracks only the child tree.
        redirect_own_stdin_stdout_to_devnull();

        let leader_raw = match i32::try_from(child.id()) {
            Ok(id) => id,
            Err(_) => return RunOutcome::PostSpawnError("child PID out of i32 range".into()),
        };
        // Drop the `std::process::Child` handle immediately so it is never used
        // for raw numeric signaling; all reaping and signaling use `RealLinuxOps`.
        drop(child);

        let mut ops = RealLinuxOps { me };
        let mut leader_exit_code: Option<i32> = None;

        // Acquire AND kernel-verify `leader_pidfd` immediately after spawn.
        let leader_pidfd = ops.open_handle(leader_raw).filter(|fd| {
            matches!(
                ops.verify_direct_child(fd),
                ChildOwnership::Live | ChildOwnership::Exited
            )
        });
        let Some(leader_pidfd) = leader_pidfd else {
            // Fail closed with zero raw numeric kills: reap/kill strictly via
            // kernel-verified direct-child handles, then emit an honest
            // `cleaned` receipt (never a misleading `spawn_error`).
            let confirmed = match kill_and_reap_loop(
                &mut ops,
                Some(leader_raw),
                None,
                &mut leader_exit_code,
                Instant::now() + Duration::from_secs(10),
            ) {
                Ok(c) => c,
                Err(e) => return RunOutcome::PostSpawnError(e),
            };
            let code_json = match leader_exit_code {
                Some(c) => c.to_string(),
                None => "null".into(),
            };
            let event_json = format!(
                "{{\"event\":\"cleaned\",\"confirmed\":{confirmed},\"leader_exited_early\":false,\"exit_code\":{code_json}}}"
            );
            let delivered = send_event(&mut control, &event_json);
            if confirmed {
                if fs::symlink_metadata(&args.tmp_dir).is_ok_and(|m| m.file_type().is_dir()) {
                    let _ = fs::remove_dir_all(&args.tmp_dir);
                }
                if !delivered {
                    cleanup_owned_temp_paths(&args.tmp_dir, &args.control_sock);
                }
                return RunOutcome::Confirmed;
            }
            return RunOutcome::PostSpawnError(
                "failed acquiring kernel-verified pidfd for stage leader".into(),
            );
        };

        if !send_event(&mut control, "{\"event\":\"ready\"}") {
            let confirmed = match kill_and_reap_loop(
                &mut ops,
                Some(leader_raw),
                Some(&leader_pidfd),
                &mut leader_exit_code,
                Instant::now() + Duration::from_secs(10),
            ) {
                Ok(c) => c,
                Err(e) => return RunOutcome::PostSpawnError(e),
            };
            if confirmed {
                cleanup_owned_temp_paths(&args.tmp_dir, &args.control_sock);
                return RunOutcome::Confirmed;
            }
            return RunOutcome::Unconfirmed;
        }

        // Wait for either a control command / control disconnect OR leader exit.
        let mut leader_exited_early = false;
        let mut disconnected = false;
        loop {
            let mut fds = [
                PollFd::new(&control, PollFlags::IN),
                PollFd::new(&leader_pidfd, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(e) => {
                    // Fail safe: tear down all verified children before returning error.
                    let _ = kill_and_reap_loop(
                        &mut ops,
                        Some(leader_raw),
                        Some(&leader_pidfd),
                        &mut leader_exit_code,
                        Instant::now() + Duration::from_secs(10),
                    );
                    return RunOutcome::PostSpawnError(format!("poll failed: {e}"));
                }
            }
            let ctrl_revents = fds[0].revents();
            let leader_revents = fds[1].revents();

            if !leader_revents.is_empty() {
                leader_exited_early = true;
                try_reap_any(&mut ops, leader_raw, &mut leader_exit_code);
                break;
            }
            if !ctrl_revents.is_empty() {
                match read_control_command(&mut control) {
                    ControlCmd::Graceful => {
                        let grace_until = Instant::now() + Duration::from_millis(400);
                        while Instant::now() < grace_until {
                            let rem_ms = grace_until
                                .saturating_duration_since(Instant::now())
                                .as_millis()
                                .min(400) as i32;
                            let mut grace_fds = [
                                PollFd::new(&control, PollFlags::IN),
                                PollFd::new(&leader_pidfd, PollFlags::IN),
                            ];
                            let timeout = rustix::event::Timespec {
                                tv_sec: (rem_ms / 1000) as _,
                                tv_nsec: ((rem_ms % 1000) * 1_000_000) as _,
                            };
                            match poll(&mut grace_fds, Some(&timeout)) {
                                Ok(0) => break,
                                Ok(_) => {
                                    if !grace_fds[1].revents().is_empty() {
                                        try_reap_any(&mut ops, leader_raw, &mut leader_exit_code);
                                        break;
                                    }
                                    if !grace_fds[0].revents().is_empty() {
                                        match read_control_command(&mut control) {
                                            ControlCmd::Disconnected => {
                                                disconnected = true;
                                                break;
                                            }
                                            ControlCmd::Terminate => break,
                                            ControlCmd::Graceful => {}
                                        }
                                    }
                                }
                                Err(Errno::INTR) => continue,
                                Err(_) => break,
                            }
                        }
                        break;
                    }
                    ControlCmd::Terminate => break,
                    ControlCmd::Disconnected => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let teardown_budget = if disconnected {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(5)
        };
        let confirmed = match kill_and_reap_loop(
            &mut ops,
            Some(leader_raw),
            Some(&leader_pidfd),
            &mut leader_exit_code,
            Instant::now() + teardown_budget,
        ) {
            Ok(c) => c,
            Err(e) => return RunOutcome::PostSpawnError(e),
        };

        let code_json = match leader_exit_code {
            Some(c) => c.to_string(),
            None => "null".into(),
        };
        let event_json = format!(
            "{{\"event\":\"cleaned\",\"confirmed\":{confirmed},\"leader_exited_early\":{leader_exited_early},\"exit_code\":{code_json}}}"
        );
        let delivered = !disconnected && send_event(&mut control, &event_json);
        if confirmed {
            // Always clean up owned engine temp storage once ECHILD is confirmed
            // so a parent crash right after receipt write cannot leak temp files.
            if fs::symlink_metadata(&args.tmp_dir).is_ok_and(|m| m.file_type().is_dir()) {
                let _ = fs::remove_dir_all(&args.tmp_dir);
            }
            if !delivered || disconnected {
                cleanup_owned_temp_paths(&args.tmp_dir, &args.control_sock);
            }
        }
        if confirmed {
            RunOutcome::Confirmed
        } else {
            RunOutcome::Unconfirmed
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::linux::{
        ChildOwnership, SupervisorOps, WaitStep, kill_and_reap_loop, parse_sig_ign_mask,
        parse_stat_state_ppid, sigchld_is_ignored,
    };
    use std::{
        collections::BTreeMap,
        time::{Duration, Instant},
    };

    #[derive(Clone, Copy)]
    struct MockProc {
        owned: bool,
        alive: bool,
        exited_unreaped: bool,
        exit_code: Option<i32>,
        open_fails: bool,
    }

    struct MockOps {
        procs: BTreeMap<i32, MockProc>,
        candidates: Vec<i32>,
        killed: Vec<i32>,
        polls: usize,
    }

    impl SupervisorOps for MockOps {
        type Handle = i32;

        fn wait_any_nohang(&mut self) -> Result<WaitStep, String> {
            // Reap any exited owned child across ALL sessions/PGIDs.
            if let Some((&pid, proc)) = self
                .procs
                .iter_mut()
                .find(|(_, p)| p.owned && p.exited_unreaped)
            {
                proc.exited_unreaped = false;
                return Ok(WaitStep::Reaped {
                    pid,
                    exit_code: proc.exit_code,
                });
            }
            if self.procs.values().any(|p| p.owned && p.alive) {
                Ok(WaitStep::StillRunning)
            } else {
                Ok(WaitStep::NoChildren)
            }
        }

        fn list_candidate_pids(&mut self) -> Result<Vec<i32>, String> {
            Ok(self.candidates.clone())
        }

        fn open_handle(&mut self, pid: i32) -> Option<Self::Handle> {
            let p = self.procs.get(&pid)?;
            if p.open_fails { None } else { Some(pid) }
        }

        fn verify_direct_child(&mut self, handle: &Self::Handle) -> ChildOwnership {
            match self.procs.get(handle) {
                Some(p) if p.owned && p.alive => ChildOwnership::Live,
                Some(p) if p.owned && p.exited_unreaped => ChildOwnership::Exited,
                _ => ChildOwnership::NotOwned,
            }
        }

        fn send_kill(&mut self, handle: &Self::Handle) {
            self.killed.push(*handle);
            if let Some(p) = self.procs.get_mut(handle) {
                p.alive = false;
                p.exited_unreaped = true;
                p.exit_code = None;
            }
        }

        fn sleep_poll_interval(&mut self) {
            self.polls += 1;
        }
    }

    #[test]
    fn parse_stat_and_sigchld_preflight_checks() {
        let sample = b"1234 (weird ) name (1)) S 42 1234 1234 0 -1\n";
        assert_eq!(parse_stat_state_ppid(sample), Some((b'S', 42)));
        let zombie = b"999 (espeak-ng) Z 42 999 999 0 -1\n";
        assert_eq!(parse_stat_state_ppid(zombie), Some((b'Z', 42)));

        let normal_status = "Name:\tsupervisor\nSigIgn:\t0000000000000000\n";
        assert_eq!(parse_sig_ign_mask(normal_status), Some(0));
        assert!(!sigchld_is_ignored(normal_status).unwrap());

        // Bit 16 (0x10000) is SIGCHLD (17) ignored.
        let ignored_status = "Name:\tsupervisor\nSigIgn:\t0000000000010000\n";
        assert!(sigchld_is_ignored(ignored_status).unwrap());
        assert!(sigchld_is_ignored("Name:\tmissing\n").is_err());
    }

    #[test]
    fn sole_separate_session_orphan_is_verified_killed_and_reaped() {
        let mut procs = BTreeMap::new();
        // Leader already exited with code 0; sole surviving child is a separate-session orphan (pid 700).
        procs.insert(
            600,
            MockProc {
                owned: true,
                alive: false,
                exited_unreaped: true,
                exit_code: Some(0),
                open_fails: false,
            },
        );
        procs.insert(
            700,
            MockProc {
                owned: true,
                alive: true,
                exited_unreaped: false,
                exit_code: None,
                open_fails: false,
            },
        );
        let mut ops = MockOps {
            procs,
            candidates: vec![700],
            killed: Vec::new(),
            polls: 0,
        };
        let mut leader_code = None;
        let confirmed = kill_and_reap_loop(
            &mut ops,
            Some(600),
            Some(&600),
            &mut leader_code,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        assert!(confirmed);
        assert_eq!(leader_code, Some(0));
        assert_eq!(ops.killed, vec![700]);
    }

    #[test]
    fn non_child_recycled_or_mismatched_proc_candidates_are_never_signaled() {
        let mut procs = BTreeMap::new();
        // PID 600 was recycled into an unrelated process (`owned: false`).
        procs.insert(
            600,
            MockProc {
                owned: false,
                alive: true,
                exited_unreaped: false,
                exit_code: None,
                open_fails: false,
            },
        );
        // PID 999 is a mismatched /proc PID-namespace desktop process (`owned: false`).
        procs.insert(
            999,
            MockProc {
                owned: false,
                alive: true,
                exited_unreaped: false,
                exit_code: None,
                open_fails: false,
            },
        );
        // PID 701 is a real owned child whose pidfd_open fails — must NOT cause raw kills.
        procs.insert(
            701,
            MockProc {
                owned: true,
                alive: true,
                exited_unreaped: false,
                exit_code: None,
                open_fails: true,
            },
        );
        let mut ops = MockOps {
            procs,
            candidates: vec![600, 999, 701],
            killed: Vec::new(),
            polls: 0,
        };
        let mut leader_code = None;
        let confirmed = kill_and_reap_loop(
            &mut ops,
            Some(600),
            Some(&600),
            &mut leader_code,
            Instant::now(), // immediate deadline
        )
        .unwrap();
        assert!(!confirmed, "unreaped child 701 must not report confirmed");
        assert!(
            ops.killed.is_empty(),
            "non-child/recycled/failed-open handles must NEVER receive SIGKILL: {:?}",
            ops.killed
        );
    }
}
