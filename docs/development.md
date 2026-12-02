# Development and test gates

Use the existing standalone checkout. Rust is the active implementation; the
Python controller under `src/playtime/` and `tests/*.py` are frozen. Do not run
Python experiments. See [AGENTS.md](../AGENTS.md) for working constraints and
[the architecture guide](rust-mvp.md) for component ownership and operation.

## Build

Cargo selects Rust 1.94.1 from `rust-toolchain.toml`. Commit `Cargo.lock`; build
with `--locked`. The workspace forbids unsafe Rust. Core values stay independent
of I/O and runtimes; serialization belongs in protocol, external effects in their
owning crates, and presentation in clients.

```sh
cargo build --locked -p playtime-server --bin playtimed -p playtime-cli --bin playtime \
  -p playtime-ui --bin playtime-ui
```

A production worker is a verified static Linux x86-64 musl bundle. Building it
requires the musl target and `/usr/bin/cc` with a linker (`build-essential` on
Ubuntu). Choose an output directory that does not exist:

```sh
rustup target add x86_64-unknown-linux-musl --toolchain 1.94.1
cargo run --locked -p xtask -- bundle-worker --output /absolute/new-bundle
```

The builder compiles a captured source snapshot. Admission and worker execution
never invoke Cargo. See [worker packaging](rust-worker-package.md) for supported
Cargo configuration, provenance, and validation.

## Required checks for Rust changes

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
python3 -m unittest discover -s tests -v
```

The Python suite stays in CI and still reads some shared Rust fixtures. A deliberate
Rust change that would break those frozen tests adds a new versioned file; see
[compatibility and goldens](rust-compatibility.md). Review intentional behavior or
schema changes, update the affected Rust goldens, and add a short compatibility
note. Never regenerate fixtures or screenshot baselines just to make tests pass.

For documentation-only edits, check the diff, relative links and anchors, and any
commands or behavior claims against the implementation. Runtime gates are needed
when behavior changes, not merely because a guide mentions them.

For [seed bundle authoring and assessment](../seed-bundles/README.md), run
`python3 scripts/test-seed-bundles.py -v`,
`python3 scripts/test-seed-assessment.py -v`, and
`python3 scripts/seed-bundle.py validate`. CI includes these offline checks.
Checker changes also run `python3 scripts/test-seed-assessment-docker.py -v`
against the existing locked local image; this exercises positive and negative
controls without running a model or executing candidate code on the host.

The [coding-repair assessments](../assessments/coding-repair-v1/README.md) also run
`python3 scripts/test-coding-repair.py -v` (offline, included in CI) and
`python3 scripts/test-coding-repair-docker.py -v` (the locked local image).
The latter checks the starters/references at every assessment revision, nineteen
targeted faults in the Reddit-derived tasks, eleven in the compound-state tasks,
the deferred no-op write case, four context-policy pricing faults, the revision 9
grader regressions and environment guard, local Python modules and executables,
dataclasses, noisy candidate imports, partial-workspace outcomes and
deadline/cancellation cleanup, including signals during container removal.
Neither helper invokes the frozen Python experiment controller or a live model.

## Choose the additional gate by the changed boundary

These gates test different properties. Passing a fixture gate does not establish
real worker, Docker, model-host, or recovery behavior.

| Change | Command | What it exercises |
| --- | --- | --- |
| Project chat driver | `cargo test -p playtime-chat --locked` | Shared controller, saved follow-up, cancellation, failed persistence and cleanup through synthetic effects |
| Read-only model roles | `cargo test -p playtime-chat -p playtime-protocol --locked`, launcher suite, and `./scripts/test-rust-native-project.sh` | Trusted schema/result validation, fresh contexts, real same-UID read-only mounts and cancellation; installed account/live role qualification remains separate |
| Worker contract invocation | `cargo test -p playtime-chat --locked`, launcher suite, then `cargo test -p playtime-chat --test contract_docker --locked -- --ignored` | Contract admission, evidence resolution, typed rejections, the repair turn and its caller deadline; then the real task binary with real Docker and a scripted loopback model. No live model, native account or caller integration |
| Native project tools | `./scripts/test-rust-native-project.sh` | Real same-UID Bubblewrap file/build/test/descendant, refusal, read-only root and shared-driver fixtures, the private slirp4netns network and per-command Cargo home, and cleanup confirmed by reaping the sandbox's init; dedicated-account sudo qualification remains separate |
| In-place project tools | `cargo test -p playtime-chat --locked` and `cargo test -p playtime-strata --locked` | The real task binary with a scripted loopback model: Docker-equivalent results and evidence, timeouts, background and escaped processes kept until the turn ends and then stopped and reaped by PID, cancellation, the fence, the environment binding and the endpoint options. No live model, project container or caller |
| Persistent project tools | `./scripts/test-rust-docker-e2e.sh --case project` | Actual project edits, uid-1000 bridge, filesystem/network boundaries, cancellation, cleanup and retained files |
| CLI/shared client | `./scripts/test-rust-cli-e2e.sh --backend fixture` | Actual CLI subprocesses over scripted authenticated HTTP; receipts, reconnect, output and downloads |
| Workbench | `./scripts/test-rust-ui-e2e.sh --backend fixture` | Workbench backend and launch recovery over scripted HTTP; also review pinned screenshots for visual changes |
| Worker/package | `./scripts/test-rust-worker-package.sh` | Frozen static bundle, detached controller, prepared-writer handoff and package verification on CPU |
| Daemon integration | `./scripts/test-rust-service-e2e.sh --case normal` | Real daemon, packaged controller, archives and clients with scripted effects and an explicit CPU test supervisor |
| Daemon restart | `./scripts/test-rust-service-e2e.sh --case lifecycle` | The normal gate's run with the daemon killed and restarted while its worker is paused, and a cancellation saved before another restart; `--backend systemd` repeats it under user systemd |
| Backend guard | `./scripts/test-rust-backend-guard.sh` | Private ownership/journal, dispatch fencing and independent stop/crash behavior with owned child processes |
| Docker adapter | `./scripts/test-rust-docker-e2e.sh --case sandbox` | Real locked Docker sandbox, isolation, deadlines and exact owned cleanup |
| Workspace capture | `./scripts/test-rust-docker-e2e.sh --case checkpoint` | Real stopped-workspace capture; additionally run the sandbox gate |
| Native effects/Docker profile/run-and-view | `./scripts/test-rust-service-e2e.sh --case run-and-view --backend docker-scripted` | Real systemd worker and Docker, scripted model, archive and client review |
| Live model path | `./scripts/test-rust-service-e2e.sh --case run-and-view --backend live` | The live Ollama path, streaming, persistence, review and cleanup |
| Strata admission and holds | `./scripts/test-rust-service-e2e.sh --case strata-holds` | The real daemon with Docker and a [scripted launcher](rust-inference-targets.md#hold-gate): Strata previews, busy and unavailable admission, refused and unverified holds, a cancelled pending hold, releases and each hold's ending. No worker, model or host |
| Strata targets | `./scripts/test-rust-service-e2e.sh --case run-and-view --backend strata` | The daemon's [hold](rust-inference-targets.md#strata-targets) of a live Strata host, then the live path's streaming, persistence, review and cleanup, and each hold's ending |
| Strata, Basalt and llama-server transport | `cargo test -p playtime-strata --locked`, then the [owned workshop smoke](rust-strata.md#live-smoke) | Synthetic HTTP/SSE failure fixtures for Responses and Chat Completions, then the actual endpoint with a saved chat turn, uid-1000 tools, follow-up and local cancellation |
| Chat launcher ownership | `python3 -m unittest discover -s scripts/chat -p 'test_*.py' -v`, then an owned [launcher smoke](rust-chat-launcher.md) | Status without startup, busy refusal, exact model lock, argument handoff, interruption/SSH loss and host restoration, and the local llama-server owner with a fake server |
| Continuous native execution | `./scripts/test-rust-continuous.sh --backend docker-scripted`, then `--backend live` | One real systemd/Docker workshop across compactions, final capture, purpose accounting and exact cleanup; live defaults to reviewed local Qwen, or `PLAYTIME_CONTINUOUS_MODEL=gpt-oss:120b` selects reviewed Framework High reasoning |
| Saved continuous recipes | `./scripts/test-rust-registered-model.sh --continuous` | Real API/workbench save, revision, launch/replay, compactions, final file and purpose accounting on local Qwen |
| Registered-model execution | `./scripts/test-rust-registered-model.sh` | Additional real Qwen API/workbench smoke, exact selection and replay; does not replace the original live gate |

The Docker gates require the already-present locked image and supported local
Docker environment. Run-and-view gates additionally require user systemd and the
pinned software Vulkan renderer. They fail when prerequisites are missing; do
not substitute fixtures. See [Docker](rust-docker.md),
[capture](rust-workspace-capture.md), and [run-and-view](rust-docker-run-and-view.md).

Run one live-model test at a time. First check that no worker is active:

```sh
systemctl --user list-units 'playtime-*' --state=active
```

The owner stays off the model host during a live run. Identity inspection is
read-only; do not change the host or refresh identities. Keep failed attempts as
records. `PLAYTIME_LIVE_ENDPOINT` selects the gate's endpoint. See
[live-model evidence and gate requirements](rust-live-model.md#evidence).

The frozen Python suite also has opt-in Docker checks for its shared helpers and
fixtures. With the locked Docker environment available:

```sh
PLAYTIME_DOCKER_TESTS=1 python3 -m unittest discover -s tests -v
```

These checks do not run Python experiments or make Python a Rust parity oracle.

The guard's process suites run only in its dedicated gate, outside default CI;
its CPU evidence does not establish production model-host access control.
Real systemd lifecycle tests are separately opt-in; their commands and ownership
bounds are in [worker lifecycle](rust-worker-lifecycle.md#real-systemd-supervision).

## Gates that are not implemented

Worker-loss recovery isn't planned (#58), so no gate covers it: the service
wrapper doesn't support `--case recovery`, and the CLI and UI wrappers take only
`--backend fixture`. The service `--case normal` and `--case lifecycle` gates run
the real CLI binary and the workbench's backend and widgets against the daemon.

Do not interpret this as an absence of Rust simulation or live execution. Those
paths are covered by the implemented gates above. A restarted daemon reattaches
to a surviving worker ([daemon](rust-daemon.md#restarting-the-daemon)); archive
recovery after worker loss remains unimplemented, and the read-only
[recovery planner](rust-recovery-contract.md) grants no mutation authority.

## Workbench development

For a private headless display, scripted daemon and workbench:

```sh
./scripts/workbench-sandbox.sh start
./scripts/workbench-sandbox.sh status
./scripts/workbench-sandbox.sh stop
```

`scripts/workbench-drive.py` drives controls and captures screenshots. The
[workbench playbook](../.claude/skills/run-workbench/SKILL.md) explains its use,
including attachment to an existing daemon. The sandbox keeps display, D-Bus and
accessibility settings separate from the desktop and retains its directory for
inspection.

The [UI guide](rust-ui.md#reviewed-screenshots) owns the exact pinned renderer,
screenshot commands and review procedure. Its [performance section](rust-ui.md#performance-measurement)
explains the bounded headless measurement and links the recorded result.

## Chat console development

To use the real chat console as a user would, in a private tmux session against
a scripted model:

```sh
python3 scripts/chat-sandbox.py start
python3 scripts/chat-sandbox.py say 'Please fix the failing test.'
python3 scripts/chat-sandbox.py screen
python3 scripts/chat-sandbox.py stop
```

`scripted-strata`, a `playtime-test-support` binary, serves the Strata fixture's
model and answers with the replies that `reply` queues. The controller, tools,
records and terminal output are real, and no GPU host is used. The
[chat console playbook](../.claude/skills/run-chat/SKILL.md) explains driving it.

## CI

[Foundation checks](../.github/workflows/foundation.yml) defines four jobs:

- `foundation`: formatting, locked Clippy/workspace tests, CLI/UI fixture wrappers,
  and the frozen Python suite.
- `worker-package`: the static worker package gate.
- `service-normal`: the real daemon/controller gate with CPU test supervision,
  then its lifecycle (daemon restart) case.
- `ui-snapshots`: reviewed screenshots using the pinned CPU Vulkan renderer.

Docker, live-model, backend-guard, and opt-in real-systemd lifecycle gates run
separately on suitable hosts. Historical test counts in dated evidence describe
those runs, not today's suite size or current test results.

### Session-neutral internal harness contract

Changes to request purposes/scopes, common allocations, or workspace capture also
run the feature-gated CPU contract gate:

```sh
cargo clippy -p playtime-engine -p playtime-runner --all-targets --features test-harness --locked -- -D warnings
cargo test -p playtime-engine --features test-harness --locked
cargo test -p playtime-runner --features test-harness --test workspace_probe --locked
```

CI runs these explicitly; the probe is excluded from default production builds.
Its own v2 golden does not replace memento goldens or native run-and-view gates.
The compaction controller gate adds a separate `compaction-policy-v1.json` golden
and explicit simulated publication acknowledgments. No host command or model call
runs in this CPU gate. The separate [continuous native gate](rust-continuous-native.md)
checks actual process continuity and final publication. The saved-recipe
API/workbench gate additionally verifies the immutable authoring and launch path.

The standalone [chat/session contract](rust-conversation.md) also runs
`cargo test -p playtime-harness --locked`. Its CPU fixtures exercise the real
private-file policy, incremental writes and crash fencing around the same
controller. They do not establish a working Strata adapter, native tools or console.
