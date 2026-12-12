# In-place project tools (opt-in)

`project-inplace-v1` lets the headless worker run its commands where
`playtime-task` itself runs, as that process's account and without a sandbox, in
the assigned checkout at its actual path. It is meant for a worker that its
caller starts inside the project's own container, where the container is the
sandbox, and for trusted same-user runs on a host. The controller, asynchronous
driver, model transport, private session journal and evidence-reference
conversion are the same as for the other backends. Docker stays the default; this
mode is selected only explicitly and never falls back to, or from, another
backend.

## Trust model

There is no sandbox. Commands have the account's ordinary filesystem, network,
device and process permissions and the controller's environment, and Playtime
sets no memory, disk, CPU or process limits. Only process ownership is scoped:
each command's processes, and whatever they leave behind, are stopped before the
turn ends.

The session state, run directory and evidence live outside the checkout but are
not isolated from the tools: they share the account, as with
[interactive host coding](rust-host-coding.md). A command could read or change
them, so receipts and reports remain claims for the caller to verify
independently, as with every worker. Callers that need records the tools cannot
change must keep them out of the account's reach, for example outside the
container. A process the tools started through another service (`systemd-run`,
`at`, an existing tmux or screen server, Docker or SSH) is not one of the
controller's descendants, so cleanup cannot find it.

## Launch

```sh
playtime-task --tool-backend in-place --environment-identity ID \
  --endpoint http://127.0.0.1:PORT/v1 --model-lock /private/model.lock.json \
  --workspace /project/checkout --run-dir /private/run \
  --request /private/run/prompt.txt [--state-dir /private/state] \
  [--allow-private-endpoint 172.17.0.1]
```

`--environment-identity` is required: 1 to 256 bytes without control
characters, naming where the tools run, such as the container image's digest.
Playtime doesn't interpret it, but it is part of the session binding, so a saved
session resumes only under the same identity. In-place mode refuses
`--image-lock` and `--native-policy`, and the other backends refuse
`--environment-identity`. Worker protocol 1, the
[contract invocation](rust-headless-worker.md#caller-supplied-output-contract),
and read-only roles (`--role setup|supervisor|reviewer`) all work in place;
editing roles name the actual checkout and may download task dependencies, while
read-only roles deny `write_file`, record `"read_only": true` in `execution`,
and expect callers running inside a container to mount the checkout read-only.

The checkout must be a directory owned by the account and not world-writable,
and must not contain the state directory, run directory, request, model lock,
output contract or the running `playtime-task`. Admission takes the project
lease that every backend shares and refuses a project with an `active` fence
left by any backend.

`run-strata.py --worker` does not start in-place workers: a caller that holds a
model with [`--hold`](rust-chat-launcher.md#hold-mode) runs `playtime-task`
directly with the lent endpoint. `--describe-protocol` reports
`"tools": "project-inplace-v1"` when this backend is selected, and lists
`"in-place": "project-inplace-v1"` in `tool_backends`, `contract_invocation`,
and `readonly_invocation`.

### Endpoint

The endpoint must be loopback unless `--allow-private-endpoint ADDRESS` names
one private IPv4 address (10.0.0.0/8, 172.16.0.0/12 or 192.168.0.0/16) that it
may use instead. Only in-place workers accept the option. A worker in a container
can't reach the host's loopback, but it can reach a hold that listens on its
network's gateway, such as Docker's default `172.17.0.1`
(`run-strata.py PROFILE --hold --listen 172.17.0.1`). Naming the one address
keeps the endpoint from pointing anywhere else. Any process that can reach a
held address can use the model while it's held, so choose a container network's
gateway, never an address on a LAN.

### Static build

`scripts/install-chat-launcher.sh --static-task` installs a static musl
`playtime-task`, which runs inside containers whatever their C library. The
script refuses a result that names a program interpreter or needs a shared
library. The musl target must be installed:
`rustup target add x86_64-unknown-linux-musl --toolchain 1.94.1`.

## Tools

The tools are `exec`, `read_file` and `write_file`, with the Docker bridge's
arguments and result keys (`workshop/tool.py`), so evidence references resolve
as they do for Docker. The differences:

- Relative paths and the default working directory use the actual checkout.
  `read_file` reads any path the account can read. `write_file` targets and
  `exec` working directories must resolve inside the checkout, following links
  and applying `..` to what they resolve to.
- `exec` runs `/bin/bash --noprofile --norc -o pipefail -c COMMAND` with stdin
  from `/dev/null` and the controller's environment, in a process group of its
  own. It keeps the first 16,384 bytes of combined output, and its limit is 90
  seconds or the turn's remaining time, which a requested `timeout_seconds` can
  only shorten. As in Docker, `exec` returns once the command has exited and its
  output is closed: a background process that keeps the output open makes it
  wait until the timeout. On timeout or cancellation the whole group gets
  SIGKILL.
- Background processes keep running until the turn ends, as they would in a
  turn's container.
- Error messages name actual paths and may differ in wording.

## Process ownership and cleanup

Each turn first checks that the checkout is still the admitted directory, that
`/bin/bash` exists and that `/proc` shows this process's PID namespace. It then
makes `playtime-task` a child subreaper, so descendants orphaned by their
parents, including ones in other process groups or sessions, are reparented to
it. Before a turn starts its first command, it writes the shared `active` fence
with the execution binding and the controller's PID. After each command it reaps
adopted processes that have exited, as a container's init would.

When the turn ends, after success, failure or cancellation, cleanup sends
SIGKILL to every process the controller still parents, found in `/proc`, and
reaps each by its own PID. It repeats this as killed processes' children are
reparented, until none remain, and only then removes the fence. It never waits
for an arbitrary child, so Tokio keeps the exit statuses of the commands it
tracks. The in-place controller starts no other child processes.

Cleanup that can't prove every process stopped within its 20-second bound
reports a residual and keeps the fence, and the worker fails without a repair
turn. That covers a process stuck in uninterruptible sleep and one that forks
faster than cleanup kills. If the controller itself is killed with SIGKILL, its
processes keep running, reparented to the host's or container's init, and the
fence stays. Inspect and stop them, then remove the fence, before launching
again; removing a container stops everything in it.

Commands share the controller's session. Start the controller without a
controlling terminal, as Devbot does; otherwise a command that reads from
`/dev/tty` stops until its timeout.

## Binding and records

The execution binding is

```json
{"capability": "project-inplace-v1", "workspace": "/project/checkout",
 "workspace_identity": {"device": 2049, "inode": 1234},
 "uid": 1000, "gid": 1000, "environment": "ID"}
```

and the conversation's workspace fingerprint is its SHA-256, so a different
checkout, account or environment identity can't resume a saved session. Startup
events, `--check-inputs` output and invocation records carry it as `execution`,
and a new session saves it as `inplace-execution.json`. The configuration uses
the `in_place_v1` tool profile: the workshop vocabulary, described without a
sandbox. Its nominal workshop allocation is fixed and enforced by nothing, so the
binding doesn't depend on the host.

## Verification

`cargo test -p playtime-chat --locked` covers admission, path resolution, the
file tools, and the real task binary with a scripted loopback model: a version-one
worker and a contract invocation, Docker-equivalent results and evidence, a
timeout, background and escaped processes that run until the turn ends and are
then stopped and reaped, cancellation, the fence, refusal to resume under another
environment identity and the endpoint options. `cargo test -p playtime-strata
--locked` covers the endpoint check.

On December 1 the same tests, built as static musl binaries, also passed inside
the Greenhouse development image as uid 1000 under Docker's init, without
network. No live model, Devbot caller or project build has used this backend yet.
