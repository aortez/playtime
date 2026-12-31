# Launching project chat from codex-launcher

The launcher runs the standalone [project chat console](rust-chat-console.md)
with a reviewed profile. The examples below use these menu names.

| Entry | Inference host | Server context | Work / summary effort |
| --- | --- | ---: | --- |
| `playtime-framework-fast` | Framework, HIP | 163,840 tokens | medium / none |
| `playtime-bird-glimmer15` | Bird PRO 5000, Glimmer 1.5 | 262,144 tokens | xhigh / low |
| `playtime-bird-mistral5-nano` | Bird PRO 5000, Mistral 5 Nano | 262,144 tokens | high / low |

Codex does not participate in the agent loop. Project tools run on the workstation
that launches the console.

For ordinary host development, use the [host coding preset](rust-host-coding.md)
with `codex-launcher playtime-bird-glimmer15 --preset coding-host`. It uses the same chat
and compaction harness with Playtime's coding prompt, your real workspace path,
and your user account's tools/filesystem/network/device access. The existing
entries continue to select the Docker workshop unless this preset is explicit.

Interactive chat defaults to `--agent-prompt playtime`, Playtime's own coding
prompt; see the [agent prompt guide](rust-agent-prompt.md). It describes the real
tools, workspace, terminal controls, and completion behavior. Playtime's existing
harness still owns compaction and execution. The startup banner names the
prompt; the prompt does not change the selected model or grant additional
filesystem/network access.

The complete instructions are frozen into each saved conversation. Start a new
conversation to use the Playtime prompt. To select or resume sessions made with
an earlier prompt, pass it: `--agent-prompt codex` for the previous default, or
`minimal` for the original short prompt. For example:

```sh
codex-launcher playtime-bird-glimmer15 --sessions --agent-prompt codex
```

Use that same selection for explicit `--session` and recovery commands. Prompt
changes are never applied silently to saved history. Headless worker and
read-only role prompts remain separate from this interactive selection.

Install from this checkout on the workstation where the project lives:

```sh
./scripts/install-chat-launcher.sh
```

This builds the release client and installs the binary, wrapper, verifier and
reviewed locks under `~/.local/lib/playtime-chat`, outside the writable project.
`PLAYTIME_CHAT_INSTALL_DIR` picks another absolute directory. `--hold-only`
installs the same files without building or installing the chat binaries, which
is all a daemon's [Strata holds](rust-inference-targets.md#strata-targets) use;
`go.sh` installs one this way beside each worker bundle.
The wrapper never imports from that directory and runs its two modules from
source, so a file added there, or a `__pycache__`, adds no code. The [headless
worker guide](rust-headless-worker.md) lists the files a worker launch reads.
It requires Python 3.11+ on both ends and the locked local Docker workshop image.
Framework uses the existing `framework` SSH alias and its Gyro owner helpers.
Bird uses `oldman@oldman-bird.local`, `~/.ssh/id_ed25519_oldman_bird_codex` and its
`.local/lib/codex-basalt/basalt-session.py` owner. The Bird profiles in this example
require [Basalt 0.12.0](rust-strata.md#identity-and-settings) and the matching
model packs on Bird. Framework retains its existing `warm-session.py` / Gyro helpers.
The legacy Bird Strata preset remains readable for historical sessions; its old
4090 hardware configuration is no longer available.
The Playtime installer does not update remote helpers, models or engines.

Use a codex-launcher build that supports standalone `[[harness]]` entries. Add
these tables to `~/.codex/codex-launcher.toml` (or the same file in `CODEX_HOME`):

```toml
[[harness]]
name = "playtime-framework-fast"
harness = "Playtime"
description = "Project chat on Framework with the tested Gyro-M fast preset."
launch = ["~/.local/lib/playtime-chat/run-strata.py", "framework-gyro-m-fast"]
status = ["~/.local/lib/playtime-chat/run-strata.py", "--status", "framework-gyro-m-fast"]
model = "qwen3.8-flash-next-gyro-gyro-m"
provider = "Strata on Framework"
context_window = 163840
effort = "medium"
tools = "project Docker; no external network"

[[harness]]
name = "playtime-bird-glimmer15"
harness = "Playtime"
description = "Muse Glimmer 1.5 on Bird PRO 5000"
launch = ["~/.local/lib/playtime-chat/run-strata.py", "bird-basalt-glimmer15"]
status = ["~/.local/lib/playtime-chat/run-strata.py", "--status", "bird-basalt-glimmer15"]
model = "bird-muse-glimmer-15-nvfp4-basalt"
provider = "Basalt on Bird"
context_window = 262144
effort = "xhigh"
tools = "project Docker; no external network"

[[harness]]
name = "playtime-bird-mistral5-nano"
harness = "Playtime"
description = "Mistral 5 Nano on Bird PRO 5000"
launch = ["~/.local/lib/playtime-chat/run-strata.py", "bird-basalt-mistral5-nano"]
status = ["~/.local/lib/playtime-chat/run-strata.py", "--status", "bird-basalt-mistral5-nano"]
model = "bird-mistral5-nano-mxfp4-basalt"
provider = "Basalt on Bird"
context_window = 262144
effort = "high"
tools = "project Docker; no external network"
```

From the project directory, select that entry in the menu, or run:

```sh
codex-launcher playtime-framework-fast
codex-launcher playtime-bird-glimmer15
# One turn, with optional machine-readable event output:
codex-launcher playtime-framework-fast --prompt 'Inspect the project and explain its tests.' --json
```

Bird serves one model at a time. Glimmer and Mistral each admit up to four
clients of the same profile across Codex, Devbot and Playtime. A request for
a different profile is refused while any client is active. After the last clean
release, a different profile can load immediately. With no new requests the
owner keeps the model warm for 30 minutes. An interruption closes admission
until the remaining clients finish and the owner stops the server. The first
verified launch hashes the whole pack. Later launches can reuse its verified
hash while file identity is unchanged.

Interactive launches show a local session picker **before starting the model**
when a resumable conversation exists. Otherwise they start a new conversation
without prompting. Saved interrupted or unavailable sessions remain untouched;
use `--sessions` to inspect them or request recovery explicitly.
Choose `0` (or Enter) for a new conversation, a numbered resumable session, or
`q` to cancel. The list shows the last user message and age for recent sessions
with the selected workspace and model identity. Empty sessions with no completed
or active turn are omitted; their logs and
session files remain on disk for troubleshooting. Sessions with changed settings,
corrupt checkpoints, or a held lease cannot be selected. Interrupted entries offer
`r<number>` to inspect their report and explicitly fork after typing `recover`.
This requires complete recorded cleanup; it never replays pending commands.
An unused recovery fork remains visible even without a completed turn.
Explicit `--session`, `--recover-compaction`, `--recover-interrupted`, and headless `--prompt` calls
bypass selection. Use a leading `--sessions` to request the picker explicitly:

```sh
codex-launcher playtime-bird-glimmer15 --sessions --workspace /absolute/project
```

Discovery checks at most 200 recent directories and displays up to 20 matches
under `--state-dir` (default `~/.local/state/playtime-chat`). Sessions saved
elsewhere remain available through `--session`. `--list-sessions` emits the same
catalog as JSON without starting inference. `--inspect-interrupted PATH` likewise
prints the validated report locally without acquiring the host. Selection validates the saved
checkpoint, and normal startup validates it again after acquiring the host.

Projects can supply a prepared `.devcontainer/devcontainer.json` environment.
Run `--prepare-environment` explicitly before its first use; normal launches only
verify and select it. See [project environments](rust-project-environments.md) for
the supported definition, offline image contract and saved-session behavior.

The current directory becomes `/work` in the tool container. Explicitly select
another project with `--workspace /absolute/path`. The console prints its private
session directory; pass `--session /that/directory` and the same project to
reopen a completed conversation, which keeps the limits it was created with.
Bracketed paste inserts one editable multiline message; Enter submits it. `/paste`
then `/end` is also supported; `/quit` exits.
Escape, Ctrl-C or `/stop` cancels a turn and waits for cleanup. Safe live stops
return to input through a recovery fork; the interrupted source stays fenced and
no input or commands are replayed. Unknown tool outcomes require explicit recovery.
A model cancellation may restart the client after confirmed inference-owner shutdown
and reacquisition; persistent host processes end at that restart. A truncated first compaction with confirmed
cleanup can be explicitly recovered into a new session:

```sh
codex-launcher playtime-framework-fast --recover-compaction /absolute/old-session --summary-tokens 4096
```

This preserves the original evidence and displays the pending message for you to
resubmit. It does not accept the cut-off summary. See the console guide for the
exact recovery conditions and tool limits. Saved conversations remain bound to
their model lock and settings: resume a Bird session with the Bird entry, and a
Framework session with the Framework entry.
Start a new conversation when switching hosts.

The launcher's effort picker does not translate settings for this independent
program. Effort is part of the reviewed model lock. The wrapper accepts a leading
`--full-verify` and/or `--sessions` before any chat arguments; remaining CLI arguments pass unchanged
to `playtime-chat`. Endpoint, model-lock and image-lock overrides are refused
because this preset owns them. Existing Codex profiles keep their own configuration
and effort controls.

## Inference ownership and verification

`scripts/chat/run-strata.py` owns an SSH forward and a client lease for the whole
chat session. Strata's warm supervisor keeps the original Gyro helper alive and
admits one client. Basalt's owner holds the same exclusive Bird host lock and
admits clients according to the loaded profile. Both retain ownership between
clients. The owner reuses an idle matching profile. Switching profiles stops the
idle engine through its original helper before loading the requested model. Active
clients cannot be evicted. Menu status checks use the read-only `--status` path
without starting or hashing a model.

After startup, the wrapper reads the helper's own session location and runs the
bundled verifier over SSH. It records actual argv, relevant environment and launch
configuration, hashes the engine executable, the Responses source and every file
of the Strata server release on every launch, and requires an exact match with the
committed model lock. The release is about 330 MB in some 6,200 files; hashing it
took under two seconds on Framework and Bird. `host.json` reports its file,
symlink and byte counts. The console separately verifies the
endpoint/template/settings identity. The wrapper never rewrites a lock to accept
a changed engine.

Model/drafter files can reuse hashes from the inference host's private
`~/.cache/playtime-chat/strata-hashes-v1-<reviewed-host-digest>.json`. Each launch
enumerates the current files and checks their device, inode, size, nanosecond
mtime and ctime. A missing or changed entry is hashed again. The verifier checks
the opened file against its pathname and rechecks all identities before publishing
the cache. Only a report matching the reviewed lock can publish it, using an
atomic replacement with mode 0600 in a caller-owned 0700 directory. Malformed or
unsafe caches fall back to hashing; a cache write failure does not invalidate an
otherwise matching report.

The first launch reads all artifacts. A new lock has a new cache, so the first
launch under the v2 Strata locks reads them all again. Later launches reuse
checksums for unchanged files; this trusts local filesystem metadata and does
not check for corruption that leaves that metadata unchanged. Force a fresh
content check with:

```sh
codex-launcher playtime-framework-fast --full-verify --workspace /absolute/project
```

Place `--full-verify` immediately after the preset, before chat arguments. A
successful full check refreshes the cache. Normal verification still checks the
current process/settings and exact reviewed manifest, even when all model hashes
are reused. Status checks never start a model or populate the cache.

Local evidence is private under `~/.local/state/playtime-launcher`. `timings.json`
records model readiness, verification and total time to starting the client;
`host.json` also records hashed/reused file and byte counts. Startup messages show
the phase durations without needing to pipe the interactive prompt through `ts`.
Remote helper logs keep their existing location. The host stays owned while the
console shuts down local tools, with up to 60 seconds for graceful client cleanup.
Only a zero client exit with confirmed cleanup sends `GYRO_RELEASE` before EOF.
The supervisor then verifies that no inference request remains and parks the
model. EOF without that release, lost SSH, verification failure or failed client
cleanup stops Strata immediately. Basalt instead blocks new admission until any
remaining peer releases, then stops the process group. Its systemd cgroup owns
the API and CUDA processes. The Strata helper watchdog retains its existing
supervisor-loss handling; neither owner adopts an unowned listening endpoint. Uncertain helper cleanup fences subsequent admission.
EOF and a terminal SSE event alone are not treated as remote termination proof.

The default is **30 minutes after the client closes**, rather than a timeout
inside an open chat. Warm status appears as `ready`. Idle expiry or explicit stop
stops the owned server. Strata uses its original helper and restoration rules;
Basalt keeps the PRO 5000's existing 300 W limit throughout. Until shutdown the
model retains its GPU/RAM allocations. No model settings or accuracy tradeoff is introduced. To release an
idle host immediately (an active chat makes this command refuse):

```sh
codex-launcher playtime-bird-glimmer15 --stop-server
codex-launcher playtime-framework-fast --stop-server
```

For Strata, the host's private `warm/policy.json` under its existing helper state directory
contains `{"idle_seconds":1800}`. Zero means retain until explicit stop or profile
switch. The policy is read on each clean release. An unavailable idle-status probe
defers expiry and retries; it never authorizes interrupting an unknown request.

The installer includes historical Strata and Basalt locks, the current Bird
locks and the [local llama-server](#local-llama-server-profiles) lock.
Ollama was retired on both hosts on November 13, 2026, including the helpers'
stop/restart hooks. It is not restarted when a console exits. No other active
inference session is evicted to make a test run.

Run the CPU fixtures without contacting a host:

```sh
python3 -m unittest discover -s scripts/chat -p 'test_*.py' -v
```

The warm supervisor's subprocess/socket ownership tests live in Notes at
`agents/test_strata_warm_session.py`; the Codex wrapper uses the same supervisor
and clean-release protocol. Framework's live cold/warm launches and explicit stop
are recorded in [warm-session evidence](../experiments/chat-console/2026-11-13-warm-session.json).

## Local llama-server profiles

Three profiles run the console against llama.cpp's `llama-server` on the
workstation itself, with no SSH, for small-model experiments; see the
[transport guide](rust-strata.md#llama-server-chat-completions). They have no
codex-launcher entry:

| Profile | Model | Context (tokens) |
| --- | --- | --- |
| `local-llama-lfm2.5-350m` | LFM2.5-350M Q8_0 | 32,768 |
| `local-llama-qwen3-1.7b` | Qwen3-1.7B Q4_K_M | 40,960 |
| `local-llama-qwen3.5-0.8b` | Qwen3.5-0.8B Q8_0 | 262,144 |

```sh
~/.local/lib/playtime-chat/run-strata.py local-llama-qwen3-1.7b
```

The preset's `llama` entry names the runtime directory, which holds
`bin/llama-server` and its `BUILD.json` record, the GGUF model, the alias to
serve it as, the context and the thread count. An optional `template` names a
chat template file that replaces the one in the GGUF. Those paths are this
workstation's, and the installer installs none of these files.

Under the console's first-turn check, which counts bytes until a server
measurement calibrates it, no full coding prompt fits the other two contexts
with the usual 16,384-token reply allowance. So those profiles name
`chat_defaults` for their workshop console: the minimal prompt and 4,096 output
tokens per call. With 4,096, the Playtime prompt would fit Qwen3-1.7B's 40,960
tokens but not LFM2.5-350M's 32,768. Options given on the command line win.
Saved conversations are matched by their prompt, so the default prompt also
applies when the picker lists them and when one reopens, but a reopened
conversation keeps its own per-call limit. One saved with another prompt reopens
with `--agent-prompt`. Host tools need a full coding prompt, so
`--preset coding-host` fits only Qwen3-1.7B, with `--tokens-per-call 4096`; it,
holds, workers and launch requests take no defaults.

LFM2.5-350M's GGUF, at its repository's latest revision, embeds a template that
drops the tool calls from earlier assistant messages, so llama-server reports
that it can't render tool calls and the transport refuses tools. LiquidAI fixed
the template in the model's own repository, `LiquidAI/LFM2.5-350M`, at revision
`9921cd4d82c0e3986887aa4b376f9446729ef8a3`. The profile serves that revision's
`chat_template.jinja`, whose SHA-256 is
`ba551d58630afa3190b1be3602e28301f3d2e9bbac978dfc49d6d825171648b6`, and the
lock's artifacts include it. llama-server strips the file's trailing newline, so
the lock's `template_sha256` is the served text's digest, not the file's. The
model's configuration allows 128,000 positions, but its model card gives a
32,768-token context, which the profile uses so that the console compacts within
it. The model calls Playtime's tools only since requests list each schema's
`type` first, and then when told to read or write a file but not when asked
about one; see [the results](rust-strata.md#tool-order-results-2026-11-26).

`scripts/chat/llama-session.py` owns the server, and the wrapper runs it from the
package with `python3 -I`. It refuses to start while any server it recorded
still runs, for any local profile, since they share the CPU; it doesn't see
llama-server processes that it didn't start. It starts llama-server on the
wrapper's loopback port with an empty environment, in a new session, set to die
with its owner. The process is recorded in `llama-session.json`, in a new
private directory under `~/.local/state/playtime-llama/PROFILE` beside the
server's log. Once `/health` and `/props` answer, the owner prints `GYRO_READY`
with the model, slot count and context, which the wrapper checks against the
lock. The wrapper then sends a heartbeat every 10 seconds. `GYRO_RELEASE`, EOF,
any other input, 35 seconds without a heartbeat, a signal or the server's own
exit ends the session, and the owner stops the server with SIGTERM, then SIGKILL
after 10 seconds. A model is never parked: each session starts a new server,
which loaded these models in 0.4–4 seconds.

The wrapper runs the verifier locally, feeding the package's copy to
`python3 -I` on stdin. It checks the recorded process's argv, start time,
environment and working directory against `/proc`, that the process holds the
loopback listening socket, the binary against `BUILD.json` and the lock, and the
GGUF's hash and quantization, and any template file's hash. Model hashes are
cached as on remote hosts; a template file is small and hashed on every check.

`--status` reports busy while any recorded server runs. `--stop-server` stops
only orphans, recorded servers whose owner has died, and leaves an owned server
to its owner. The launcher suite covers the owner with a fake server: release,
EOF and unexpected input, a busy refusal, a killed owner taking its server
down, a server that exits or never becomes ready, orphan-only stops, a template
file and refused profiles. It also covers chat defaults for new, picked and
reopened conversations, given options and host tools, and refuses malformed
defaults before a host starts. The transport guide records the live results for
[Qwen3-1.7B](rust-strata.md#local-llama-server-result-2026-11-25),
[the smaller models](rust-strata.md#small-model-results-2026-11-25) and
[the tool order](rust-strata.md#tool-order-results-2026-11-26).

## Session picker check (November 13, 2026)

The installed launcher was exercised through a real terminal: cancel before
model startup, select Bird's saved session, and select a new Framework
conversation. Both live conversations completed a file-reading turn and closed
cleanly. The menus appeared in 0.03–0.08 seconds; model startup followed selection.
Bird resumed the previous completed checkpoint. Both hosts ended idle with
Ollama absent, no running owned project containers, and Bird's original 450/420 W
limits restored. This is a session/lifecycle check, not a harness benchmark.
See [the recorded evidence](../experiments/chat-console/2026-11-13-session-picker.json).

They exercise refusal, handoff and cleanup with fake SSH and client processes.
Real project tool behavior, server configuration and restoration require the
separate owned live smoke.

## Initial live check

The November 13 [launcher evidence](../experiments/chat-console/2026-11-13-launcher-framework-fast.json)
records a real current-directory project repair through the installed launcher:
four tests passed, the agent turn took 13.8 seconds, and the full startup/work/
restoration took 84.4 seconds. Full artifact verification accounted for 46.1
seconds. A separate SIGINT during reasoning stopped the client, cleaned up its
project container and restored Framework in about two seconds. Both runs used a
32K harness budget with the server still allocated 160K; these are integration
smokes, not full-context throughput or coding-quality comparisons.

The subsequent [cache comparison](../experiments/chat-console/2026-11-13-cached-verification.json)
used the installed launcher for a full check and a cached check, each followed by
the same successful project-tool smoke and confirmed host restoration. Time to
starting the chat client fell from 65.9 to 20.8 seconds; verification fell from
45.9 to 0.3 seconds. The cached launch reused all 15 model/drafter file hashes
(93.8 GB) while freshly hashing the engine and Responses source (52.4 MB).
These are fresh-session startup measurements, not saved-history reopening or
generation benchmarks. The cache remains populated for subsequent normal launches.

The [Bird launcher check](../experiments/chat-console/2026-11-13-launcher-bird-fast.json)
qualified `playtime-bird-fast` at its full 131,072-token allocation. A short first
turn wrote and read a project file; a second launch reopened the same saved
conversation and read the file using the retained history. Both turns completed,
and both helper exits restored the original 450/420 W limits and active Ollama.
The initial artifact check took 80.3 seconds; the cached check took 0.4 seconds,
with 35.8 seconds total to starting the resumed chat client. This exercises the
CUDA console, tools, resume and normal cleanup; it does not measure a populated
128K context or coding quality.

## One-shot launch contract

A caller can run `~/.local/lib/playtime-chat/run-strata.py PROFILE --describe-launch` without
acquiring a model. The JSON response identifies schema 1, `launcher_v1`, the prompt
byte limit and a profile-specific cleanup timeout. This is capability inspection,
not readiness or a reservation. Model and effort settings remain profile-owned.
Both launch flags must directly follow the profile.

`~/.local/lib/playtime-chat/run-strata.py PROFILE --launch-request /absolute/request.json` accepts
only that request, without additional chat flags:

```json
{"schema_version":1,"launch_id":"example","workspace":"/absolute/project","prompt_file":"/absolute/prompt.md","prompt_sha256":"<64 lowercase hex digits>","receipt_file":"/private/caller/receipt.json","timeout_seconds":600}
```

The request and prompt must be bounded regular files; keys are strict. The receipt
parent must already exist, belong to the caller and have no group/other access.
The wrapper retains an exclusive `receipt.json.started` claim before acquiring
an actor. A claim or existing receipt rejects re-entry, including after a crash;
a fresh deliberate attempt needs a new receipt path; the launch ID only correlates
the request with its receipts. Do not remove a claim to retry an
uncertain task. The claim is evidence, not a recovery command.

The wrapper freezes the validated prompt into its private evidence, selects a
fresh `coding-host` one-shot conversation and uses the existing owner, model
verification and chat path. The task timeout includes startup, verification and
the turn. SIGINT, SIGTERM or SIGHUP requests cancellation, including while the
request is still being claimed; the caller must then allow the
advertised cleanup budget before deciding that ownership is unresolved. Host
coding remains trusted same-user execution with its ordinary network access.

The terminal receipt adds `inference_owner` to the client's completion fields.
Each cleanup field is `confirmed`, `not_acquired`, or `unresolved`. Tool confirmation
requires the client's correlated completion and a reaped client; inference
confirmation requires normal owner release without transport failure or cleanup
deadline escalation. A normal release may leave a shared model warm. Process exit
alone does not substitute for either acknowledgement. Publication exposes complete
JSON atomically and never overwrites another receipt. File and parent-directory
sync must succeed before the wrapper acknowledges publication.

The client's raw output (`client.stdout`, `client.stderr`), the helper's log
(`owner.log`), the copied prompt, the client completion and `exit.json` stay in the
launcher's private evidence directory, which the wrapper's first stderr line names.
The wrapper writes only a few short status lines to stderr itself, so a caller that
leaves its pipes unread can't stall the deadline or cleanup. Missing or invalid
receipts must remain unknown to callers; this interface never automatically
resumes/replays a request.

On November 20, 2026, a separately installed copy of this launcher ran these
requests on Framework with `framework-gyro-m-fast`:

- A one-turn repair from a cold start finished in 42 seconds. The model fixed a
  one-line bug and ran the project's test. The receipt recorded `completed` with
  both cleanups `confirmed`, and the model was kept warm. The caller's stdout
  stayed empty and its stderr held four status lines; the client's output and the
  helper's log were in the evidence directory.
- Replaying that request was refused before anything was acquired. Its receipt
  was unchanged and no run directory was created.
- A second request received SIGTERM 20 seconds into its turn. The wrapper exited
  143 two seconds later with `cancelled` and both cleanups `confirmed`, and the
  server stopped instead of staying warm.
- A third received SIGTERM 19 ms after starting, once its claim existed. The
  wrapper exited 143 with `cancelled` and both cleanups `not_acquired`, without
  creating a run directory.
- One attempt failed before SSH connected, because `framework.local` briefly
  didn't resolve. Its receipt recorded `failed`, with `local_tools`
  `not_acquired` and `inference_owner` `unresolved`: an SSH failure can't prove
  that nothing started on the host.

These are integration checks, not coding-quality measurements.

## Hold mode

A calling process that runs its own client, such as the experiment daemon for a
[Strata target](rust-inference-targets.md#strata-targets), can hold a host
instead of starting chat:

```sh
run-strata.py framework-gyro-m-fast --describe-hold
run-strata.py framework-gyro-m-fast --hold [--full-verify] [--listen ADDRESS]
```

`--describe-hold` reads only the local package. It prints the `hold_v1` protocol,
the profile's model lock and the startup, verification and cleanup timeouts a
caller should budget for. For a profile whose holds accept `--listen`, it also
prints `"listen": "loopback-or-private-ipv4"`.

The forward listens on `127.0.0.1` unless `--listen ADDRESS` names another
address of this host: a loopback address, or a private IPv4 address in
10.0.0.0/8, 172.16.0.0/12 or 192.168.0.0/16. The address must belong to one of
the host's interfaces, so `0.0.0.0`, public addresses and host names are refused.
This lets a client in a container on this host reach the model through its
network's gateway, such as `172.17.0.1` on Docker's default bridge, which can't
reach the host's loopback. Any process that can reach the address can use the
model while it's held, so choose a container network's gateway, never an address
on a LAN. A profile with a local llama-server refuses `--listen`, because the
server itself listens only on loopback. A refused address is a usage error.

`--hold` first reads the helper's read-only status and refuses a busy or
unreachable host before owning it. It then acquires the host through the same
helper, readiness check, verifier and forward as chat, and keeps the
heartbeat while it holds the host. Its stdout carries only JSON events, one per
line, each with `schema_version: 1`, `protocol: "hold_v1"`, `event` and `profile`.
Helper messages and the wrapper's own status lines go to stderr, and the
evidence directory keeps the helper's log and `host.json`.

| Event | When | Other fields |
| --- | --- | --- |
| `held` | The host passed the readiness and file checks against the lock. | `endpoint`, `model_lock`, `model_lock_sha256`, `ready`, the verifier's whole `report`, `helper_logs`, `evidence`, `timings` |
| `refused` | The hold ended before `held`, so no client could have used the endpoint. | `reason`, `message`, `inference_owner` |
| `ended` | The hold ended after `held`. | `ending`, `released`, `inference_owner`, `owner_exit`, and `message` after a failure |

Each hold writes either `refused` or `held` followed by `ended`. Only a usage
error writes nothing to stdout; it exits 1 before anything is read or acquired.
A caller that reaches EOF without a terminal event, as after SIGKILL, must treat
the host as `unresolved`. A refusal's `reason` is `busy`, `host_unavailable`,
`mismatch`, `verification_failed`, `startup_timeout`, `verification_timeout`,
`abandoned`, `signal` or `failed`.

The caller's only command is `release` followed by a newline on stdin. It parks
the warm model, as a clean chat exit does, so the next hold reuses it. Every
other ending stops the server: EOF on stdin, any other input, a lost helper or a
signal. `ending` names it: `released`, `closed`, `protocol_error`, `lost`,
`signal` or `failed`. Any input or EOF before `held` abandons the hold. So a
caller must send `release` only after its own client has finished with confirmed
cleanup, and otherwise just close stdin.

`released` reports whether the wrapper asked the helper to park the model.
`inference_owner` takes the one-shot receipt's values: `not_acquired` when the
helper never started, `confirmed` when it exited normally after the wrapper's EOF
within the cleanup timeout and without a lost transport, and `unresolved`
otherwise. A helper that exits before that EOF, whatever its code, leaves the
host `unresolved`. The wrapper exits 0 only for `released` or `closed` with the
owner `confirmed`, with 128 plus the signal number after a signal, and with 1
otherwise.

Socket closure and terminal events on the endpoint are observations, not proof
that remote inference stopped. A caller whose client may have left inference
running must close the hold without `release`, so the helper stops the server.
