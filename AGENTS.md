# Playtime

This repository is a Rust local-model experiment controller and a disposable
Docker workshop. Work in the existing standalone checkout; do not create linked
Git worktrees unless the user explicitly requests an exception.

- `crates/` and `xtask/`: Rust controller, effects, service, clients, and packaging.
- `recipes/`: reviewed Rust recipe catalog.
- `src/playtime/` and `tests/*.py`: frozen Python controller and tests; keep the
  controller independent of third-party Python packages.
- `workshop/`: image definition, locked packages, fixed container tool bridge.
- `experiments/`: historical Python recipes, study plans, and results.
- `prompts/` and `seeds/`: versioned experimental inputs.
- `models/` and `environments/`: small identity lock files; commit these.
- `.playtime/` and `runs/`: local image archives and run records; never commit.

Rust is the target. Its MVP (#16) is released as v0.1.0; `docs/rust-mvp.md` says
how its parts fit and how to run it. `docs/development.md` maps checks to changes.
The Python controller is frozen: don't modify
`src/playtime/` or `tests/*.py`, and don't run Python experiments. It is no
longer a parity oracle, the legacy compatibility matrix is retired, and legacy
archives and fixtures no longer constrain Rust. The committed Rust goldens are
the spec. The Python suite stays in CI for now; some of its tests read Rust
files, so a deliberate Rust change that would break one adds a new versioned
file instead (see `docs/rust-compatibility.md`).

The Rust foundation is a root Cargo workspace under `crates/`. Keep
`playtime-core` independent of I/O, async runtimes, HTTP, databases, and UI;
`playtime-protocol` owns wire types and serialization/schema dependencies.
`playtime-engine` owns the bounded controller and replaceable external effects.
Its simulator must drive the same controller and never execute command text on
the host. See `docs/rust-controller.md` for dispatch, deadline, and accounting
invariants. Changes to the session-neutral contract also run
`cargo test -p playtime-runner --features test-harness --test workspace_probe --locked`.
Compaction-policy changes also run
`cargo test -p playtime-engine --features test-harness --locked`;
its deterministic controller gate does not establish native process continuity.
Native compaction changes also run `./scripts/test-rust-continuous.sh --backend docker-scripted`
and then `--backend live` sequentially; see `docs/rust-continuous-native.md`.
`playtime-harness` wraps that controller for standalone chat turns and private
saved conversations. Run `cargo test -p playtime-harness --locked` for its changes.
For isolated profiles keep session state outside tool write roots; explicit host
coding keeps records separate but cannot isolate them from same-user tools.
Commit observations before dispatch,
and never replay an unfinished turn. The explicit compaction-recovery fork may
carry only the last completed history after a fully observed, length-limited first
summary and confirmed cleanup; it must preserve the fenced source and reject
work/tool calls or uncertain/missing evidence. General stopped-turn recovery is a
separate fork: live user cancellation may automatically create it only after complete
terminal/cleanup records and observed tool outcomes; otherwise require explicit
inspection and acknowledgement. Retain the source,
carry a bounded evidence notice, and acknowledge unknown tool outcomes. Never replay
pending effects or treat project cleanup as remote inference termination.
See `docs/rust-conversation.md`; its CPU
fixtures do not establish Strata transport, host tools or a runnable console.
`playtime-chat` supplies the asynchronous project driver and basic terminal client;
it must use that same controller. Run `cargo test -p playtime-chat --locked` for
its changes. Keep model deadlines and cancellation independent of record fsync,
never dispatch after a failed observation commit, and run owned cleanup on every
exit path. Its Strata endpoint must be held and verified by the external host
owner. See `docs/rust-chat-console.md`; saved completed sessions resume, interrupted
sources remain fenced. Safe live cancellation forks completed history without replay;
uncertain remote inference requires confirmed owner shutdown and reacquisition before
continuing. Launcher-managed server startup stays outside the client.
The owner wrapper and installer live under `scripts/chat/` and
`scripts/install-chat-launcher.sh`; see `docs/rust-chat-launcher.md`. For changes,
run `python3 -m unittest discover -s scripts/chat -p 'test_*.py' -v`, then an
explicitly owned live smoke for host handoff changes. Status must remain read-only,
busy hosts must be refused, and actual host artifacts must match the reviewed
model lock before starting the client. Keep the host owned through tool cleanup.
Interactive `--preset coding-host` is an explicit trusted same-user profile,
separate from Docker experiments and dedicated-account workers. It has ordinary
host filesystem/network/device access and uses systemd user scopes for owned
process cleanup, not access isolation. See `docs/rust-host-coding.md`. Run
`PLAYTIME_TEST_HOST_TOOLS=1 python3 -m unittest discover -s scripts/chat -p test_host_tools.py -v`
and `cargo test -p playtime-chat --test host --locked -- --include-ignored` for
host adapter changes. Preserve persistent process handles across turns and
compaction within a live CLI; never replay them on saved-conversation resume.
Project-owned development images use explicit preparation; see
`docs/rust-project-environments.md`. Normal launches must never build images or
execute repository lifecycle hooks. Preserve saved environment locks and the
legacy general-workshop inventory. Validate new images with actual project builds
and an owned chat/restart smoke, in addition to the bridge probe and fixtures.
The opt-in `project-native-v1` worker adapter uses a reviewed root-owned policy,
a fixed installed helper and Bubblewrap after dropping to a dedicated account.
Keep controller state/evidence outside tool mounts and host loopback out of each
command's private network, preserve the shared workspace lease and uncertain-tool
fence, issue a cleanup receipt only after reaping the sandbox's init, and never
fall back to unrestricted execution.
Run `./scripts/test-rust-native-project.sh` for native-tool changes; this same-UID
namespace gate does not establish privileged launch or dedicated-account isolation.
See `docs/rust-native-project-tools.md` for separate installed-account qualification.
The opt-in `project-inplace-v1` worker adapter runs the Docker bridge's tools
without a sandbox where `playtime-task` runs, such as inside the project's own
container, and binds a caller-supplied environment identity. Keep its results and
evidence equal to Docker's, the shared lease and fence, one process group per
command killed on timeout or cancellation, and turn-end cleanup that kills and
reaps every process the controller parents, by PID only, before removing the
fence. Its records share the account with the tools, as with host coding. Select it
only explicitly, never fall back to or from it, and accept a private endpoint
address only through `--allow-private-endpoint`. Run `cargo test -p playtime-chat
--locked` for in-place changes; see `docs/rust-inplace-tools.md`.
Fresh read-only model roles use the same harness/native driver with explicit
`playtime-readonly-v1` capability; see `docs/rust-readonly-model-roles.md`. Preserve
worker/report v1, require read_only policy and a bounded pinned output contract,
keep raw invalid output, keep the opt-in repair turn bounded to one, and never
resume worker/reviewer contexts across roles.
Schema validity grants no domain authority. Run chat/protocol, launcher and native
namespace gates for changes; fixtures do not qualify installed accounts or live roles.
Editing workers may instead select the additive `playtime-worker-contract-v1`
invocation with a caller-supplied result contract; see `docs/rust-headless-worker.md`.
Keep it beside worker/report v1 without changing v1 bytes or events, resolve evidence
only from the same invocation, and keep its repair turn opt-in and bounded to one.
Also run `cargo test -p playtime-chat --test contract_docker --locked -- --ignored`
for its Docker path; its scripted model qualifies no live role.
`playtime-strata` adapts the installed stateless Responses API, and a local CPU
llama-server's Chat Completions, to shared model requests; it never owns a model
server or executes tools. Freeze the endpoint's
model/template/settings plus independently verified host artifacts, keep missing
usage unknown, and never replay an ambiguous request. Bind llama-server to its
per-process `/props` marker; its owner, `scripts/chat/llama-session.py`, starts
it with an empty environment and never parks it. Run its CPU fixtures and
the explicitly owned live workshop smoke sequentially for transport changes;
see `docs/rust-strata.md`. Socket closure and terminal SSE events are observations,
not remote termination authority. A fixture or HIP smoke does not qualify CUDA,
and a CPU llama-server smoke qualifies no GPU backend.
`playtime-storage` owns synchronous portable archive I/O. Preserve its distinction
between writer-confirmed live frontiers and offline recovered markers. Never
retry a stopped writer or promote uncommitted bytes. See `docs/rust-storage.md`
for publication, file/link policy, limits, and failure-test contracts.
`playtime-runner` integrates the controller and storage through incremental
scripted or worker-supplied native effects. Preserve committed-intent dispatch
barriers, independent
timer/cancel servicing, late checkpoint receipts, actual log-byte accounting,
and incomplete evidence on uncertain writes. See `docs/rust-archive-driver.md`.
Its demo must explicitly capture the actual executing image through `/proc/self/exe`;
preparation accepts an explicit worker bundle. Latest-receipt observers never
promote a discovered marker or wait on filesystem work.
`playtime-backend-guard` owns private backend-host leases, durable dispatch fencing
and independent stop servicing. Keep its journal outside experiment archives and
retain replay tombstones. Wire observations are not held termination authority.
See `docs/rust-backend-guard.md`; run `./scripts/test-rust-backend-guard.sh` for
guard changes. Its owned-child CPU gate does not establish production host access
control, Ollama ownership or real systemd enforcement.
`playtime-docker` owns bounded native Docker transport and the owned sandbox.
Keep Docker/process dependencies outside core/engine. Preserve precommitted
resource ownership, exact identity checks, absolute timers, uncertain-exec fencing
and aggregate cleanup bounds. See `docs/rust-docker.md`; explicitly run
`./scripts/test-rust-docker-e2e.sh --case sandbox` for adapter changes when the
locked local environment is available. The
sandbox gate is not checkpoint publication or production run-and-view evidence.
The separate `playtime-docker::project` profile mounts one explicit project at
`/work`; it never changes the experiment volume/capture profile. It enforces the
same process/network limits, but has no aggregate project disk quota. Keep its
exclusive lease, durable unresolved-container marker and session state outside
the project. Also run `./scripts/test-rust-docker-e2e.sh --case project` for that
profile; cleanup must preserve project files and never clear an uncertain create.
Stopped-workspace capture owns bounded unextracted candidates, not writer receipts.
See `docs/rust-workspace-capture.md`; run the additional Docker `--case checkpoint`
gate for capture changes. Keep embedded helper digests tied to the frozen worker
build and preserve pending-exporter fencing through final cleanup.
`playtime-worker` composes the real runner and private worker control; `xtask`
builds verified static bundles from a staged source snapshot. Preserve the same
owned prepared writer through Begin, and never invoke Cargo during admission or
worker execution. See `docs/rust-worker-package.md`; run
`./scripts/test-rust-worker-package.sh` for worker/package changes. This CPU gate
does not replace real systemd, Docker/live run-and-view, or daemon restart gates.
`playtime-server` owns HTTP/auth in modules separate from lifecycle coordination;
`playtime-client` owns native transport and acknowledged event reconnect.
`playtime-local` shares credential/discovery file policy. Keep HTTP fixture
provenance explicit, and do not treat serializable API frontiers as writer
receipts. See `docs/rust-http-api.md` for the application boundary and conformance
tests. HTTP fixture tests use temporary roots and port zero, and must not launch
experimental workers. `playtimed` supplies normal production simulation through
the same handlers; see `docs/rust-daemon.md` and run
`./scripts/test-rust-service-e2e.sh --case normal` for daemon integration changes,
and `--case lifecycle` for daemon startup or restart changes. Its CPU test
supervisor is explicitly separate from real systemd enforcement; worker-loss
recovery isn't implemented and isn't planned (#58).
`playtimed --docker-scripted` runs the frozen `docker-two-session` recipe in a
packaged systemd worker with real Docker. See `docs/rust-docker-run-and-view.md`;
run `./scripts/test-rust-service-e2e.sh --case run-and-view --backend docker-scripted`
for native-effect, Docker-profile or run-and-view changes when user systemd and the
locked image are available. `--ollama-endpoint` adds the live model, called
directly; see `docs/rust-live-model.md`. Run `--backend live` for live-path changes,
and `--backend strata` for Strata-target changes (`docs/rust-inference-targets.md`),
one live-model test at a time, after checking that no Playtime worker is active.
Strata admission or hold changes also run `--case strata-holds`, which needs no model.
Long live runs come from the reviewed `recipes/*.toml` catalog (`--recipes`). The
runner's bounds check them, and each archive freezes its recipe and seeds; see
`docs/rust-recipes.md`. Recipe limits change only with the owner's review.
`playtime-cli` owns clap parsing/presentation. Shared connection resolution,
durable launch receipts, cursor files and verified downloads belong in
`playtime-client`; keep these independent of clap/egui. Local I/O stays outside
UI render loops. `playtime-test-support` owns native-client subprocess fixtures,
isolated roots, readiness deadlines and owned-process cleanup. See
`docs/rust-cli.md`; run `./scripts/test-rust-cli-e2e.sh --backend fixture` for CLI
changes. The service-normal gate runs the real CLI against the daemon; never
substitute fixtures for it or claim they establish daemon behavior.
`playtime-ui` owns egui presentation and a separate view model. Keep network,
private files, JSON parsing, hashing, image decoding and memory diffs outside
render callbacks. Use shared client receipts/downloads; closing or detaching the
UI never cancels a run. Preserve generation/run identity checks and bounded
history/image work. See `docs/rust-ui.md`; run the UI fixture wrapper for UI
changes. Review screenshot differences using the pinned software Vulkan renderer;
never silently skip or regenerate baselines. Service-normal and Docker/live gates
exercise the workbench's backend and widgets against the real daemon; do not
treat fixture tests, including their lost-launch recovery, as evidence for those
paths.
Commit `Cargo.lock`; ignore
`target/`. Validate Rust changes with `cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`, and
`cargo test --workspace --locked`, plus the Python suite below. See
`docs/rust-foundation.md` for the scope and versioning rules. Keep runtime,
service, database, and GUI dependencies in their owning crates. When Rust
behavior changes on purpose, update the affected behavioral or schema goldens and
add a short reviewed note to `docs/rust-compatibility.md`; do not automatically
regenerate them just to make a test pass.

Run the frozen Python suite with `python3 -m unittest discover -s tests -v`.

Preserve these properties:

- Experiment/Docker model commands execute only inside the workshop as uid 1000.
  Opt-in native worker commands use the fixed dedicated-account sandbox policy;
  model arguments never select identities, privileged helpers or mounts.
- Explicit interactive host coding runs as the invoking user without a sandbox.
  Keep that trust model and tool contract distinct from isolated worker profiles.
- Opt-in in-place worker commands also run without a sandbox, as the task's
  account wherever its caller started it. Playtime scopes only their processes and
  time; any isolation comes from the caller's environment, such as a container.
- Logs, input archives, controller code, and Docker access stay outside it.
- `memento_turns_v1` starts a new conversation each session; only workspace files
  persist. Other internal policies must use explicit request purposes/scopes and
  versioned archive records, never fabricated memento sessions. The run-scoped
  probe is test-only and establishes no native process-continuity behavior.
- Limits and cleanup are enforced by the controller and container lifetime.
- Keep partial inference visible; never report unknown token usage as zero.
- Archived model text and filenames must be escaped in generated HTML.
- Reruns verify identities and archived inputs; do not silently update locks.

Changing workshop sources requires a deliberate `prepare --refresh` and a new
locked image. Preserve existing run records and image archives.
