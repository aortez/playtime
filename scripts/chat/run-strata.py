#!/usr/bin/env python3
"""Own a reviewed remote Strata session, verify it, and run installed Playtime chat.

Configuration and locks sit next to this program, outside the selected project.
Status checks only invoke the remote helper's read-only status command.
"""

import sys

if __name__ == "__main__":
    # Run as a program, the launcher never imports from its own directory, and it
    # runs its two modules from their source, never from or into __pycache__. So
    # a file added to the package, such as one named like an optional
    # standard-library module, adds no code. `os` is already loaded or frozen, so
    # importing it searches nothing.
    import os

    _package = os.path.dirname(os.path.realpath(__file__))
    sys.path[:] = [entry for entry in sys.path if os.path.realpath(entry or os.curdir) != _package]
    # They load one at a time with this directory off the import path, so at load
    # time each may import only the standard library.
    for _name in ("launch_protocol", "project_environment"):
        # A caller that already loaded one, such as from bytes it verified, keeps it.
        if _name not in sys.modules:
            _path = os.path.join(_package, _name + ".py")
            with open(_path, "rb") as _source:
                _module = sys.modules[_name] = type(sys)(_name)
                _module.__file__ = _path
                exec(compile(_source.read(), _path, "exec"), _module.__dict__)

import hashlib
import ipaddress
import json
import os
from pathlib import Path
import queue
import re
import select
import shlex
import signal
import socket
import stat
import subprocess
import tempfile
import threading
import time

PACKAGE = Path(__file__).resolve().parent
STATUS_TIMEOUT = 8
VERIFY_TIMEOUT = 600
HOLD_PROTOCOL = "hold_v1"
# A hold caller's only command. EOF or any other input ends the hold without it.
HOLD_RELEASE = b"release\n"
# What --hold --listen accepts besides loopback: RFC 1918 addresses, such as a
# container network's gateway on this host.
PRIVATE_NETWORKS = tuple(ipaddress.IPv4Network(network)
                         for network in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"))
HOLD_LISTEN = "loopback-or-private-ipv4"


def log(message):
    print(f"Playtime: {message}", file=sys.stderr, flush=True)


class HostError(RuntimeError):
    """A host failure with a reason that a hold caller records."""

    def __init__(self, reason, message):
        super().__init__(message)
        self.reason = reason


class Hold:
    """The calling process's side of hold mode.

    Events go to stdout as one JSON object per line. The caller's only command is
    `release` on stdin, which parks the warm model. EOF, any other input or a
    signal ends the hold without it, so the helper stops the server.
    """

    def __init__(self, profile, listen):
        self.profile = profile
        # The address the forwarded endpoint listens on.
        self.listen = listen
        self.source = sys.stdin.fileno()
        self.received = b""
        self.reported = False
        self.ending = None
        self.failure = None
        # The session records these as the helper starts and ends.
        self.acquired = self.released = self.confirmed = False
        self.owner_exit = None

    def emit(self, event, **fields):
        try:
            print(json.dumps({"schema_version": 1, "protocol": HOLD_PROTOCOL, "event": event,
                              "profile": self.profile, **fields}), flush=True)
        except OSError:
            # A caller that stopped reading can't release the hold either.
            pass

    def poll(self, timeout=0):
        """The caller's ending, if it sent one: released, closed or protocol_error."""
        if not select.select([self.source], [], [], timeout)[0]:
            return None
        chunk = os.read(self.source, len(HOLD_RELEASE) - len(self.received))
        if not chunk:
            return "closed"
        self.received += chunk
        if self.received == HOLD_RELEASE:
            return "released"
        return None if HOLD_RELEASE.startswith(self.received) else "protocol_error"

    def check(self):
        """Health hook before the host is held: any caller input abandons the hold."""
        if not self.reported and self.poll() is not None:
            raise HostError("abandoned", "the caller ended the hold before the host was held")

    def held(self, **fields):
        self.emit("held", **fields)
        self.reported = True

    def serve(self, drain, healthy):
        """Keep the host, with its heartbeat, until the caller ends the hold."""
        while self.ending is None:
            drain()
            healthy()
            self.ending = self.poll(.1)

    def settle(self, released, owner_exit, transport_failed):
        """Record the helper's end. As for a launch receipt, only its normal exit
        after the wrapper's EOF, with no lost transport, confirms the host."""
        self.released, self.owner_exit = released, owner_exit
        self.confirmed = owner_exit == 0 and not transport_failed

    def finish(self, result, signals):
        """Report the one terminal event and return the hold's exit code."""
        owner = "not_acquired" if not self.acquired else "confirmed" if self.confirmed else "unresolved"
        failure = self.failure
        # Other exceptions can have a `reason` of their own, so only a HostError names one.
        reason = (failure.reason if isinstance(failure, HostError)
                  else "signal" if isinstance(failure, InterruptedError) else "failed")
        failed = result or 1
        if not self.reported:
            self.emit("refused", reason=reason, message=str(failure or "the host was not held"),
                      inference_owner=owner)
            return failed
        if self.ending is None:
            self.ending = {"signal": "signal", "host_unavailable": "lost"}.get(reason, "failed")
        message = {} if failure is None else {"message": str(failure)}
        self.emit("ended", ending=self.ending, released=self.released, inference_owner=owner,
                  owner_exit=self.owner_exit, **message)
        return 0 if result == 0 and self.ending in ("released", "closed") and owner == "confirmed" else failed


def ssh(preset):
    return ["ssh", *[os.path.expanduser(arg) for arg in preset["ssh_options"]], "-T",
            "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ConnectTimeout=5",
            "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"]


def remote(preset, *args):
    return [preset["host"], shlex.join(args)]


def helper(preset, *args):
    """The owner helper's command: over SSH, or beside this wrapper for a local llama-server."""
    if "llama" in preset:
        return [sys.executable, "-I", str(PACKAGE / "llama-session.py"), *args]
    return ssh(preset) + remote(preset, "python3", preset["helper"], *args)


def status_report(preset, profile):
    """The helper's read-only status, or down/unknown when it can't be read."""
    try:
        result = subprocess.run(helper(preset, "--status", profile),
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=STATUS_TIMEOUT)
        if result.returncode:
            report = {"state": "down" if result.returncode == 255 else "unknown",
                      "message": "remote helper status failed"}
        else:
            report = json.loads(result.stdout)
            if not isinstance(report, dict) or "state" not in report:
                raise ValueError("invalid helper status")
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        report = {"state": "unknown", "message": str(error)}
    return report


def status(preset, profile):
    print(json.dumps(status_report(preset, profile)))
    return 0


def private_run_directory():
    root = Path.home() / ".local/state/playtime-launcher"
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    meta = root.lstat()
    if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o077:
        raise RuntimeError(f"launcher state must be a private, caller-owned directory: {root}")
    return Path(tempfile.mkdtemp(prefix=time.strftime("%Y%m%dT%H%M%S-") , dir=root))


def stop_process(process, grace):
    import launch_protocol

    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=launch_protocol.KILL_GRACE)


def check_ready(ready, lock, preset=None):
    identity = lock["identity"]
    if identity.get("service") == "llama_server":
        expected = {"model": identity["model"], "context": identity["context_tokens"],
                    "parallel": identity.get("parallel", 1)}
        if {key: ready.get(key) for key in expected} != expected:
            raise HostError("mismatch", "llama-server returned a different model, context or slot count")
        return
    is_basalt = identity.get("service") == "basalt"
    if is_basalt:
        drafting = (preset or {}).get("drafting", "mtp8")
    elif lock.get("host", {}).get("quantization", "").startswith("STRATA_"):
        drafting = "off"
    else:
        drafting = "dflash2"
    slots = ready.get("engine_slots", ready.get("parallel"))
    clients = ready.get("parallel")
    basalt_slots_bad = (
        is_basalt
        and (
            slots != lock["identity"]["parallel"]
            or not isinstance(clients, int)
            or isinstance(clients, bool)
            or clients < 1
            or clients > slots
        )
    )
    if (ready.get("model") != lock["identity"]["model"]
            or ready.get("context") != lock["identity"]["context_tokens"]
            or ready.get("drafting") != drafting
            or basalt_slots_bad):
        raise HostError("mismatch", "helper returned a different model, context or drafting preset")


def check_host(report, lock):
    if report.get("host") != lock["host"]:
        raise HostError("mismatch", "running host artifacts/settings differ from the reviewed model lock; client not started")


def worker_arguments(args, read_only=False):
    """Resolve worker session metadata without treating an opaque ID as a path."""
    allowed = {"--workspace", "--run-dir", "--request", "--state-dir", "--worker-session",
               "--protocol-version", "--wall-seconds", "--generated-tokens", "--tokens-per-call",
               "--model-seconds", "--tool-backend", "--native-policy",
               "--output-contract", "--output-contract-sha256"}
    allowed |= {"--caller-deadline-unix-ms", "--repair-turns"}
    if read_only:
        allowed |= {"--role"}
        allowed -= {"--worker-session"}
    else:
        allowed |= {"--evidence-property"}
    values = {}
    index = 0
    while index < len(args):
        name, separator, value = args[index].partition("=")
        if name not in allowed or name in values:
            raise RuntimeError("unsupported or duplicate worker argument")
        if not separator:
            index += 1
            if index == len(args):
                raise RuntimeError("missing worker argument value")
            value = args[index]
        values[name] = value
        index += 1
    if any(name not in values for name in ("--workspace", "--run-dir", "--request")):
        raise RuntimeError("worker needs --workspace, --run-dir and --request")
    if values.get("--protocol-version", "1") != "1":
        raise RuntimeError("unsupported worker protocol")
    if read_only and (values.get("--role") not in ("setup", "supervisor", "reviewer")
                      or values.get("--tool-backend") != "native"
                      or not values.get("--native-policy")
                      or not values.get("--output-contract")
                      or not re.fullmatch(r"[0-9a-f]{64}", values.get("--output-contract-sha256", ""))
                      or values.get("--repair-turns", "0") not in ("0", "1")):
        raise RuntimeError("read-only invocation needs an explicit role, native policy, output contract/hash "
                           "and at most one repair turn")
    # A worker's output contract selects the contract invocation; its options
    # mean nothing to a version-one worker.
    contract = not read_only and "--output-contract" in values
    if not read_only and not contract and values.keys() & {"--output-contract-sha256", "--evidence-property", "--repair-turns",
                                                           "--caller-deadline-unix-ms"}:
        raise RuntimeError("contract options need --output-contract")
    if contract and (not re.fullmatch(r"[0-9a-f]{64}", values.get("--output-contract-sha256", ""))
                     or values.get("--repair-turns", "0") not in ("0", "1")):
        raise RuntimeError("worker contract invocation needs an output contract hash and at most one repair turn")
    root = Path(values["--workspace"]).resolve(strict=True)
    for name in (("--run-dir", "--request", "--output-contract") if read_only or contract else ("--run-dir", "--request")):
        if Path(values[name]).resolve(strict=True).is_relative_to(root):
            raise RuntimeError("worker records and request must stay outside the project")
    selected = ["--workspace", str(root)]
    if "--worker-session" in values:
        session = values["--worker-session"]
        if not re.fullmatch(r"ptc-[0-9a-f]{64}" if contract else r"ptw-[0-9a-f]{64}", session):
            raise RuntimeError("invalid Playtime worker session ID")
        state = Path(values.get("--state-dir", str(Path.home() / ".local/state/playtime-chat")))
        source = state / session
        if not (source / "config.json").is_file():
            raise RuntimeError("saved worker session unavailable; no automatic fresh fallback")
        selected += ["--session", str(source)]
    # Devbot sends the assignment only after its process-start receipt is durable.
    # No SSH ownership or model activity is allowed before that release gate.
    request = Path(values["--request"])
    descriptor = os.open(request, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor, "rb") as source:
        metadata = os.fstat(source.fileno())
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid() or metadata.st_mode & 0o077:
            raise RuntimeError("worker request must be a private owned regular file")
        frozen = source.read(256 * 1024 + 1)
    delivered = sys.stdin.buffer.read(256 * 1024 + 1)
    if not frozen or len(frozen) > 256 * 1024 or delivered != frozen:
        raise RuntimeError("worker startup gate differs from the frozen assignment")
    return selected, hashlib.sha256(frozen).hexdigest()


def worker_option(args, key, default=None):
    for index, arg in enumerate(args):
        name, equals, value = arg.partition("=")
        if name == key:
            if equals:
                return value
            if index + 1 >= len(args):
                raise RuntimeError(f"{key} needs a value")
            return args[index + 1]
    return default


def chat_defaults(preset, profile):
    """A profile's defaults for its workshop console, from its reviewed preset."""
    defaults = preset.get("chat_defaults", {})
    if (not isinstance(defaults, dict) or not set(defaults) <= {"agent_prompt", "tokens_per_call"}
            or not isinstance(defaults.get("agent_prompt", "codex"), str)
            or type(defaults.get("tokens_per_call", 1)) is not int or defaults.get("tokens_per_call", 1) < 1):
        raise RuntimeError(f"{profile} has invalid chat defaults")
    return defaults


def session(preset, profile, args, launch=None, signals=None, hold=None):
    # Wrapper flags precede chat arguments, so a prompt whose text is literally
    # "--full-verify" remains an ordinary prompt value.
    import launch_protocol
    import project_environment

    worker = args[:1] == ["--worker"]
    read_only = args[:1] == ["--read-only"]
    headless = worker or read_only
    client_environment = dict(os.environ)
    client_environment.pop("PLAYTIME_CHAT_RESTART_FILE", None)
    if headless:
        # Authentication belongs to the SSH owner, not the local harness child.
        client_environment.pop("SSH_AUTH_SOCK", None)
        args = args[1:]
    full_verify = force_picker = False
    environment = None
    selected_preset = None
    while args:
        if args[0] in ("--full-verify", "--sessions"):
            full_verify |= args[0] == "--full-verify"
            force_picker |= args[0] == "--sessions"
            args = args[1:]
        elif args[0] in (launch_protocol.REQUEST_FLAG, launch_protocol.DESCRIBE_FLAG):
            raise RuntimeError(f"{args[0]} must directly follow the profile")
        elif args[0] == "--preset" or args[0].startswith("--preset="):
            if selected_preset is not None:
                raise RuntimeError("select only one chat preset")
            if "=" in args[0]:
                selected_preset, args = args[0].split("=", 1)[1], args[1:]
            else:
                if len(args) < 2:
                    raise RuntimeError("--preset needs a value")
                selected_preset, args = args[1], args[2:]
        elif args[0] == "--environment":
            if len(args) < 2 or environment is not None:
                raise RuntimeError("--environment needs one selection")
            environment, args = args[1], args[2:]
        elif args[0] == "--prepare-environment":
            if read_only:
                raise RuntimeError("read-only invocations cannot prepare a Docker environment")
            if full_verify or force_picker or environment is not None or selected_preset is not None:
                raise RuntimeError("environment preparation accepts only --workspace")
            # Isolated mode keeps the package directory off this run's import path too.
            return subprocess.call([sys.executable, "-I", str(PACKAGE / "project_environment.py"), *args[1:]])
        else:
            break
    for arg in args:
        if arg.split("=", 1)[0] in ("--endpoint", "--model-lock", "--image-lock"):
            raise RuntimeError(f"{arg.split('=', 1)[0]} is owned by this preset")
    native = read_only or (worker and worker_option(args, "--tool-backend", "docker") == "native")
    contract = worker and worker_option(args, "--output-contract") is not None
    chat_preset = selected_preset or "workshop"
    if chat_preset not in ("workshop", "coding-host", "mouse", "spacewars") or (headless and selected_preset is not None):
        raise RuntimeError("--preset coding-host/mouse/spacewars are interactive chat presets")
    host_tools = not headless and chat_preset in ("coding-host", "mouse", "spacewars")
    preset_args = ["--preset", selected_preset] if selected_preset else []
    if (native or host_tools) and environment is not None:
        raise RuntimeError("host/native tools cannot select a Docker environment")
    executable = PACKAGE / ("playtime-task" if headless else "playtime-chat")
    lock_path = PACKAGE / preset["model_lock"]
    image_path = PACKAGE / "general.lock.json"
    # Read local resources before touching the remote host.
    lock_bytes = lock_path.read_bytes()
    lock = json.loads(lock_bytes)
    service = lock["identity"].get("service", "strata")
    protocol_args = [] if service == "strata" else ["--model-lock", str(lock_path)]
    transport = {"basalt": "basalt-responses-v1",
                 "llama_server": "llama-chat-completions-v1"}.get(service, "strata-responses-v1")
    # A hold lends the host to its caller and starts no client.
    if hold is None:
        if not native and not host_tools:
            json.loads(image_path.read_text())
        if not executable.is_file() or not os.access(executable, os.X_OK):
            raise RuntimeError("playtime-chat is not installed beside this wrapper")
    if args in (["--help"], ["-h"], ["--version"], ["-V"]) or (headless and "--describe-protocol" in args):
        if args in (["--help"], ["-h"]):
            print("Launcher options (before chat arguments): --full-verify rehashes model files; "
                  "--sessions opens the local session picker. --stop-server releases an idle warm model. "
                  "--prepare-environment builds the project devcontainer; --environment general|LOCK selects an environment. "
                  "--preset coding-host uses the default coding prompt and normal host tools without Docker. "
                  "Interactive launches pick when a resumable conversation exists; otherwise they start a new one.", flush=True)
        return subprocess.call([str(executable), *protocol_args, *args, *preset_args], env=client_environment)
    if args == ["--stop-server"]:
        if read_only:
            raise RuntimeError("read-only invocation requires role and input arguments")
        return subprocess.call(helper(preset, "--stop"), stdin=subprocess.DEVNULL)
    args = [*args, *preset_args]
    # A profile whose context can't hold the default prompt and the usual reply
    # allowance names smaller defaults for its workshop console, and options
    # given here win. Saved conversations are matched by their prompt, so its
    # default applies to every invocation.
    workshop_chat = not headless and not host_tools and hold is None and launch is None
    defaults = chat_defaults(preset, profile) if workshop_chat else {}
    if "agent_prompt" in defaults and "--agent-prompt" not in project_environment.chat_options(args):
        args = [*args, "--agent-prompt", defaults["agent_prompt"]]
    selection_args = args
    if headless:
        selection_args, request_sha256 = worker_arguments(args, read_only)
        if read_only or contract:
            args = [*args, "--request-sha256", request_sha256]
    if headless:
        if force_picker:
            raise RuntimeError("workers cannot use the session picker")
        role_args = ["--role", worker_option(args, "--role")] if read_only else []
        described = subprocess.run([str(executable), "--describe-protocol", *protocol_args, *role_args], check=True,
                                   capture_output=True, text=True, timeout=5, env=client_environment)
        protocol = json.loads(described.stdout)
        if protocol.get("protocol") != ("playtime-readonly" if read_only else "playtime-worker") or protocol.get("version") != 1:
            raise RuntimeError("unsupported Playtime worker protocol")
        if read_only and (protocol.get("capability") != "playtime-readonly-v1"
                          or worker_option(args, "--role") not in protocol.get("roles", [])
                          or protocol.get("output_contract") != "json-schema-subset-v1"
                          or protocol.get("report") != "structured-result-v1"
                          or protocol.get("continuation") != "none"
                          or protocol.get("transport") != transport
                          or int(worker_option(args, "--repair-turns", "0")) > protocol.get("repair_turns", 0)
                          or (worker_option(args, "--caller-deadline-unix-ms") is not None
                              and protocol.get("caller_deadline") != "unix-ms-v1")):
            raise RuntimeError("installed task lacks the read-only invocation contract")
        offered = protocol.get("contract_invocation", {})
        if contract and (offered.get("capability") != "playtime-worker-contract-v1"
                         or offered.get("output_contract") != "json-schema-subset-v1"
                         or offered.get("report") != "structured-result-v1"
                         or offered.get("evidence") != "evidence-ref-v1"
                         or offered.get("continuation") != "completed-session-only"
                         or offered.get("transport") != transport
                         or int(worker_option(args, "--repair-turns", "0")) > offered.get("repair_turns", 0)
                         or (worker_option(args, "--caller-deadline-unix-ms") is not None
                             and offered.get("caller_deadline") != "unix-ms-v1")):
            raise RuntimeError("installed task lacks the worker contract invocation")
        if native and protocol.get("tool_backends", {}).get("native") != "project-native-v1":
            raise RuntimeError("installed worker lacks project-native-v1")
    # Refuse unknown chat options before touching the remote host. Workshop chat
    # also gets this from the environment scan, which host and native tools skip.
    if hold is None:
        project_environment.workspace_arguments(selection_args)
    client_args = [str(executable), "--model-lock", str(lock_path)]
    if hold is None and not native and not host_tools:
        image_path = project_environment.resolve(selection_args, PACKAGE, environment)
        json.loads(image_path.read_text())
        client_args += ["--image-lock", str(image_path)]
    if headless:
        checked = subprocess.run([*client_args, "--check-inputs", *args], stdin=subprocess.DEVNULL,
                                 capture_output=True, text=True, timeout=10, env=client_environment)
        if checked.returncode:
            raise RuntimeError(checked.stderr.strip() or "worker input validation failed")
    options = {arg.split("=", 1)[0] for arg in args}
    if options & {"--select-session", "--list-sessions", "--inspect-interrupted"} and not options & {"--prompt", "--prompt-file", "--session", "--recover-compaction", "--recover-interrupted"}:
        return subprocess.call([*client_args, *args])
    explicit = headless or launch is not None or hold is not None or bool(
        options & {"--session", "--recover-compaction", "--recover-interrupted", "--prompt", "--prompt-file"})
    if force_picker and explicit:
        raise RuntimeError("--sessions cannot be combined with a session, recovery or one-shot prompt")
    pick = force_picker
    if sys.stdin.isatty() and not explicit and not force_picker:
        try:
            listed = subprocess.run([*client_args, "--list-sessions", *args],
                                    stdout=subprocess.PIPE, text=True, check=True)
        except KeyboardInterrupt:
            return 130
        except subprocess.CalledProcessError as error:
            # The client already printed the workspace/selection diagnostic.
            return error.returncode if error.returncode > 0 else 128 - error.returncode
        entries = json.loads(listed.stdout)
        pick = any(entry["state"] == "ready" for entry in entries)
        if not pick and entries:
            log("No resumable conversations; starting a new one. Use --sessions to inspect or recover saved sessions.")
    if pick:
        try:
            picked = subprocess.run([*client_args, "--select-session", *args],
                                    stdout=subprocess.PIPE, text=True, check=True)
        except KeyboardInterrupt:
            return 130
        except subprocess.CalledProcessError as error:
            return error.returncode if error.returncode > 0 else 128 - error.returncode
        choice = json.loads(picked.stdout)
        if choice["cancelled"]:
            return 0
        if choice["session"] is not None:
            args = [*args, "--session", choice["session"]]
        if choice.get("recover_interrupted") is not None:
            args = [*args, "--recover-interrupted", choice["recover_interrupted"]]
            if choice.get("acknowledge_uncertain_tools"):
                args.append("--acknowledge-uncertain-tools")
    # A saved conversation keeps its own per-call limit.
    if "tokens_per_call" in defaults and not project_environment.chat_options(args).keys() & {
            "--tokens-per-call", "--session", "--recover-compaction", "--recover-interrupted"}:
        args = [*args, "--tokens-per-call", str(defaults["tokens_per_call"])]
    # Startup timings exclude time spent choosing a conversation.
    started_at = time.monotonic()
    verifier = (PACKAGE / "verify-strata-host.py").read_bytes()
    evidence = private_run_directory()
    log(f"session evidence: {evidence}")
    if launch is not None:
        launch.freeze(evidence)
    restart_file = evidence / "restart.json"
    interactive = not headless and launch is None and hold is None and not options & {"--prompt", "--prompt-file"}
    if interactive:
        client_environment["PLAYTIME_CHAT_RESTART_FILE"] = str(restart_file)
    # Only a hold may listen on another address, which `hold` has checked.
    listen = "127.0.0.1" if hold is None else hold.listen
    with socket.socket() as reservation:
        reservation.bind((listen, 0))
        port = reservation.getsockname()[1]
    if "llama" in preset:
        # A local llama-server listens on the reserved port itself.
        command = helper(preset, profile, "--port", str(port))
    else:
        remote_port = preset.get("port", 8080)
        command = ssh(preset) + ["-o", "ExitOnForwardFailure=yes", "-L", f"{listen}:{port}:127.0.0.1:{remote_port}"]
        command += remote(preset, "python3", preset["helper"], profile)
    owner = child = verification = heartbeats = None
    events = queue.Queue(maxsize=256)
    stopped = threading.Event()
    failed = threading.Event()
    # A one-shot launch records signals from before its claim; share that list.
    signals = [] if signals is None else signals
    previous = {}
    result = 1
    owner_code = None

    def receive(stream, channel):
        try:
            while line := stream.readline(16385):
                if len(line) > 16384:
                    raise RuntimeError("oversized helper output")
                events.put_nowait((channel, line))
        except (OSError, ValueError, RuntimeError, queue.Full):
            failed.set()

    def heartbeat():
        try:
            while not stopped.is_set():
                owner.stdin.write(".\n")
                owner.stdin.flush()
                stopped.wait(10)
        except (OSError, ValueError):
            failed.set()

    def interrupted(signum, _frame):
        signals.append(signum)

    def healthy():
        if signals:
            raise InterruptedError(f"received signal {signals[0]}")
        if launch is not None:
            launch.check()
        if hold is not None:
            hold.check()
        if failed.is_set() or owner.poll() is not None:
            raise HostError("host_unavailable", "lost the inference host owner")

    def drain():
        nonlocal ready, state_dir
        while True:
            try:
                channel, line = events.get_nowait()
            except queue.Empty:
                return
            transcript.write(f"{channel}: {line}")
            transcript.flush()
            if channel == "stderr":
                # A launch caller reads owner.log instead, so an unread caller pipe
                # can never stall this loop's deadline or cleanup.
                if launch is None:
                    print(line, end="", file=sys.stderr, flush=True)
                owner_label = {"basalt": "Basalt", "llama_server": "llama-server"}.get(service, "Gyro-M")
                prefixes = [f"{owner_label}: {verb} {profile}; logs: " for verb in ("starting", "reusing")]
                prefix = next((p for p in prefixes if line.startswith(p)), None)
                if prefix:
                    state_dir = line[len(prefix):].strip()
                    path = Path(state_dir)
                    if not path.is_absolute() or not re.fullmatch(r"\d{8}T\d{6}Z-\d+", path.name):
                        raise RuntimeError("unrecognized helper session path")
                    if not str(path.parent).endswith("/" + preset["state_parent"]):
                        raise RuntimeError("unexpected helper state directory")
            elif line.startswith("GYRO_READY "):
                if ready is not None:
                    raise RuntimeError("duplicate helper readiness report")
                ready = json.loads(line[len("GYRO_READY "):])

    ready = state_dir = None
    transcript = (evidence / "owner.log").open("x")
    try:
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            previous[sig] = signal.signal(sig, interrupted)
        if signals:
            raise InterruptedError(f"received signal {signals[0]}")
        owner = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, text=True, start_new_session=True)
        if launch is not None:
            launch.note("inference")
        if hold is not None:
            hold.acquired = True
        for channel in ("stdout", "stderr"):
            threading.Thread(target=receive, args=(getattr(owner, channel), channel), daemon=True).start()
        heartbeats = threading.Thread(target=heartbeat, daemon=True)
        heartbeats.start()
        deadline = time.monotonic() + preset["startup_timeout"]
        while ready is None or state_dir is None:
            drain()
            healthy()
            if time.monotonic() >= deadline:
                raise HostError("startup_timeout", "owned model startup deadline exceeded")
            time.sleep(.1)
        check_ready(ready, lock, preset)
        model_ready_seconds = time.monotonic() - started_at
        mode = "full hashing" if full_verify else "reuse hashes of unchanged files"
        log(f"model ready in {model_ready_seconds:.1f}s; verifying artifacts ({mode})…")
        start = time.monotonic()
        with (evidence / "verify-input.py").open("xb") as source:
            source.write(verifier)
        with (evidence / "verify-input.py").open("rb") as source, (evidence / "host.json").open("xb") as report, (evidence / "verify.log").open("xb") as errors:
            verify_args = ["-", state_dir, "--expected-host", json.dumps(lock["host"])]
            if full_verify:
                verify_args.append("--full-verify")
            local = [sys.executable, "-I", *verify_args] if "llama" in preset else None
            verification = subprocess.Popen(local or ssh(preset) + remote(preset, "python3", *verify_args),
                                            stdin=source, stdout=report, stderr=errors, start_new_session=True)
            while verification.poll() is None:
                drain()
                healthy()
                if time.monotonic() - start > VERIFY_TIMEOUT:
                    raise HostError("verification_timeout", "host verification deadline exceeded")
                time.sleep(.1)
            if verification.returncode:
                raise HostError("verification_failed", f"host verification failed; see {evidence / 'verify.log'}")
        report = json.loads((evidence / "host.json").read_text())
        check_host(report, lock)
        healthy()
        verification_seconds = time.monotonic() - start
        stats = report["verification"]
        timings = {"model_ready_seconds": model_ready_seconds,
                   "verification_seconds": verification_seconds,
                   "launcher_ready_seconds": time.monotonic() - started_at,
                   "verification": stats}
        (evidence / "timings.json").write_text(json.dumps(timings, indent=2) + "\n")
        verified = (f"verified in {verification_seconds:.1f}s; {stats['reused_files']} cached, "
                    f"{stats['hashed_files']} hashed ({stats['hashed_bytes'] / 1e9:.2f} GB read)")
        if hold is not None:
            endpoint = f"http://{listen}:{port}/v1"
            log(f"{verified}; holding {profile} at {endpoint} for the caller")
            hold.held(endpoint=endpoint, model_lock=preset["model_lock"],
                      model_lock_sha256=hashlib.sha256(lock_bytes).hexdigest(), ready=ready,
                      report=report, helper_logs=state_dir, evidence=str(evidence), timings=timings)
            hold.serve(drain, healthy)
            result = 0
        else:
            log(f"{verified}; starting {profile} {'read-only invocation' if read_only else 'worker' if worker else 'chat'} in {project_environment.workspace_arguments(selection_args)[0]}")
            streams = {}
            if launch is not None:
                args = launch.attach(args)
                # The client's raw output stays with this run's evidence, for the same reason.
                streams = {name: (evidence / f"client.{name}").open("xb") for name in ("stdout", "stderr")}
            try:
                child = subprocess.Popen([str(executable), "--endpoint", f"http://127.0.0.1:{port}/v1",
                                          *client_args[1:], *args],
                                         stdin=subprocess.DEVNULL if headless or launch is not None else None,
                                         env=client_environment, **streams)
            finally:
                for stream in streams.values():
                    stream.close()
            if launch is not None:
                launch.note("tools")
            while child.poll() is None:
                drain()
                healthy()
                time.sleep(.1)
            result = child.returncode if child.returncode >= 0 else 128 - child.returncode
    except InterruptedError as error:
        result = 128 + signals[0]
        log(f"stopping {'chat' if hold is None else 'the hold'} and restoring the inference host…")
        if hold is not None:
            hold.failure = error
    except Exception as error:
        log(str(error))
        if hold is not None:
            hold.failure = error
    finally:
        # Keep the owner heartbeats alive until local tool cleanup has had its
        # full grace period. Only successful, confirmed cleanup permits parking;
        # every other EOF asks the owner to shut the model down.
        for sig in previous:
            signal.signal(sig, signal.SIG_IGN)
        for process, grace in ((verification, launch_protocol.VERIFIER_STOP_GRACE),
                               (child, launch_protocol.CLIENT_CLEANUP_GRACE)):
            try:
                stop_process(process, grace)
            except (OSError, subprocess.TimeoutExpired) as error:
                log(f"local child cleanup was not confirmed: {error}")
                result = 1
        stopped.set()
        if heartbeats is not None:
            heartbeats.join(timeout=launch_protocol.HEARTBEAT_JOIN)
            if heartbeats.is_alive():
                result = 1
        if owner is not None:
            # The owner speaks for the model only by exiting after this EOF or
            # release. An earlier exit is lost ownership, whatever its code.
            if owner.poll() is not None:
                failed.set()
            park = result == 0 and child is not None and child.returncode == 0 and not failed.is_set() and not signals
            if hold is not None:
                # Only the caller's release parks the model; every other ending stops it.
                park = result == 0 and hold.ending == "released" and not failed.is_set() and not signals
            if launch is not None:
                completion, _ = launch.read_completion()
                park = park and launch.local_tools(child, completion) == "confirmed" and launch.outcome(child, completion, signals) == "completed"
            try:
                if park:
                    owner.stdin.write("GYRO_RELEASE\n")
                    owner.stdin.flush()
                owner.stdin.close()
            except (OSError, ValueError):
                pass
            deadline = time.monotonic() + preset["cleanup_timeout"]
            while owner.poll() is None and time.monotonic() < deadline:
                try:
                    drain()
                except Exception:
                    pass
                time.sleep(.1)
            if owner.poll() is None:
                failed.set()
                log("host restoration was not confirmed; inspect the helper logs before another launch")
                try:
                    stop_process(owner, launch_protocol.OWNER_STOP_GRACE)
                except (OSError, subprocess.TimeoutExpired) as error:
                    log(f"SSH cleanup was not confirmed: {error}")
                result = 1
            owner_code = owner.returncode
            if owner_code != 0:
                result = 1
            if hold is not None:
                hold.settle(park, owner_code, failed.is_set())
            try:
                drain()
            except Exception:
                pass
        transcript.close()
        if launch is not None:
            launch.finish(child=child, owner_code=owner_code, signals=signals,
                          transport_failed=failed.is_set())
            # A launch only exits 0 when its own receipt says the turn completed
            # and both cleanup classes are settled. An existing nonzero or signal
            # exit code stays as the wrapper already reported it.
            if result == 0 and not launch.succeeded():
                result = 1
        (evidence / "exit.json").write_text(json.dumps({"client_exit": None if child is None else child.returncode,
            "owner_exit": owner_code, "exit": result}) + "\n")
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    if result == 75 and interactive and owner_code == 0 and not failed.is_set() and not signals:
        request = project_environment.read_private(restart_file)
        if not isinstance(request, dict) or set(request) != {"session"} or not isinstance(request["session"], str):
            raise RuntimeError("invalid chat restart request")
        destination = Path(request["session"])
        if not destination.is_absolute() or not (destination / "config.json").is_file():
            raise RuntimeError("restart requires a saved conversation")
        log("inference owner stopped; reacquiring it for the recovered conversation")
        return destination
    return result


def resume_arguments(args, destination):
    """Keep launch settings, replacing only the old conversation selection."""
    result = []
    args = iter(args)
    for arg in args:
        option = arg.split("=", 1)[0]
        if option in ("--session", "--recover-interrupted", "--recover-compaction"):
            if "=" not in arg:
                next(args)
        elif option not in ("--sessions", "--acknowledge-uncertain-tools"):
            result.append(arg)
    return [*result, "--session", str(destination)]


def describe_hold(preset, profile):
    """Advertise hold mode and the deadlines a caller should budget for."""
    description = {"schema_version": 1, "protocol": HOLD_PROTOCOL, "profile": profile,
                   "model_lock": preset["model_lock"], "startup_timeout": preset["startup_timeout"],
                   "verify_timeout": VERIFY_TIMEOUT, "cleanup_timeout": preset["cleanup_timeout"]}
    # A local llama-server listens only on loopback, so its holds take no --listen.
    if "llama" not in preset:
        description["listen"] = HOLD_LISTEN
    print(json.dumps(description))
    return 0


def listen_address(value):
    """The address a hold's forward listens on: a loopback address, or a private
    IPv4 address of one of this host's interfaces, such as a container network's
    gateway. Any process that can reach it can use the model while it's held."""
    try:
        address = ipaddress.IPv4Address(value)
    except ValueError:
        raise RuntimeError(f"--listen needs an IPv4 address, not {value!r}") from None
    if not address.is_loopback and not any(address in network for network in PRIVATE_NETWORKS):
        raise RuntimeError(f"--listen accepts only a loopback or private address, not {address}")
    # Linux binds only an address that one of its interfaces has.
    with socket.socket() as probe:
        try:
            probe.bind((str(address), 0))
        except OSError as error:
            raise RuntimeError(f"--listen {address} is not an address of this host: {error}") from None
    return str(address)


def hold(preset, profile, args):
    """Lend the verified host to a calling process until it releases or closes the hold."""
    usage = "usage: run-strata.py PROFILE --hold [--full-verify] [--listen ADDRESS]"
    full_verify, listen = False, None
    while args:
        if args[0] == "--full-verify" and not full_verify:
            full_verify, args = True, args[1:]
        elif args[0] == "--listen" and listen is None and len(args) > 1:
            listen, args = args[1], args[2:]
        else:
            raise RuntimeError(usage)
    if listen is not None and "llama" in preset:
        raise RuntimeError(f"{profile} runs a local llama-server, which listens only on loopback; "
                           "its holds take no --listen")
    listen = "127.0.0.1" if listen is None else listen_address(listen)
    args = ["--full-verify"] if full_verify else []
    state = Hold(profile, listen)
    # Record signals from the start, so that every hold ends with one terminal event.
    signals = []
    previous = {sig: signal.signal(sig, lambda signum, _frame: signals.append(signum))
                for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    try:
        current = status_report(preset, profile)
        if signals:
            state.failure = InterruptedError(f"received signal {signals[0]}")
            return state.finish(128 + signals[0], signals)
        # Status is read-only, so a busy host is refused before any ownership.
        if current["state"] not in ("ready", "starts_on_launch"):
            state.failure = HostError("busy" if current["state"] == "busy" else "host_unavailable",
                                      current.get("message") or f"host status is {current['state']}")
            return state.finish(1, signals)
        try:
            result = session(preset, profile, args, signals=signals, hold=state)
        except Exception as error:
            # A failure that escapes the session still gets its terminal event.
            log(str(error))
            state.failure, result = error, 1
        return state.finish(result, signals)
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def one_shot(preset, profile, request_path):
    """Honor exactly one launcher_v1 request and report through its own receipt."""
    import launch_protocol

    # Record signals before the claim exists. After it, every exit must publish a
    # receipt, and a signal is still a cancellation.
    signals = []
    previous = {sig: signal.signal(sig, lambda signum, _frame: signals.append(signum))
                for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    try:
        launch = launch_protocol.begin(preset, profile, request_path)
        if signals:
            launch.abort(f"received signal {signals[0]}", signals)
            return 128 + signals[0]
        try:
            return session(preset, profile, launch.chat_arguments(), launch=launch, signals=signals)
        except BaseException as error:
            # Actor acquisition flags keep early failures distinct from unknown cleanup.
            launch.abort(error, signals)
            raise
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def main(args):
    import launch_protocol

    report = args[:1] == ["--status"]
    if report:
        args = args[1:]
    config = json.loads((PACKAGE / "presets.json").read_text())
    if config.get("schema_version") != 1:
        raise RuntimeError("unsupported preset configuration")
    if not args or args[0] not in config["profiles"]:
        raise RuntimeError("use run-strata.py [--status] " + "|".join(config["profiles"]) + " [CHAT ARGS]")
    profile, extra = args[0], args[1:]
    if report and extra:
        raise RuntimeError("status accepts only a profile")
    preset = config["profiles"][profile]
    if report:
        return status(preset, profile)
    if extra[:1] == ["--describe-hold"]:
        if len(extra) != 1:
            raise RuntimeError("--describe-hold accepts only a profile")
        return describe_hold(preset, profile)
    if extra[:1] == ["--hold"]:
        return hold(preset, profile, extra[1:])
    if extra[:1] == [launch_protocol.DESCRIBE_FLAG]:
        if len(extra) != 1:
            raise RuntimeError(f"{launch_protocol.DESCRIBE_FLAG} accepts only a profile")
        return launch_protocol.describe(preset, profile)
    if extra[:1] == [launch_protocol.REQUEST_FLAG]:
        if len(extra) != 2 or extra[1].startswith("-"):
            raise RuntimeError("usage: run-strata.py PROFILE "
                               f"{launch_protocol.REQUEST_FLAG} /absolute/request.json")
        return one_shot(preset, profile, extra[1])
    while True:
        outcome = session(preset, profile, extra)
        if not isinstance(outcome, Path):
            return outcome
        extra = resume_arguments(extra, outcome)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        sys.exit(main(sys.argv[1:]))
    except Exception as error:
        log(str(error))
        sys.exit(1)
