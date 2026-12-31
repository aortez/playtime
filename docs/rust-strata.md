# Strata, Basalt and llama-server transports

`playtime-strata` implements the model-transport part of
[#207](https://github.com/aortez/playtime/issues/207). It accepts the shared
`ModelRequest` and returns canonical `ModelResponse` / `Outcome` values. Engine
policy, private conversation storage, server ownership, tools and presentation
remain outside the adapter. The live developer example connects it to
`playtime-harness::Session` and the existing isolated Docker workshop.

Supported profiles are a single-slot Strata server or a Basalt server with one
to four slots reached through loopback HTTP, normally an independently owned
SSH forward. Only an [in-place worker](rust-inplace-tools.md#endpoint) may
instead name one private IPv4 address, such as a container network's gateway.
Requests use stateless `/v1/responses` with complete history, `store:false`,
streaming and a strictly positive output limit. Image parts use `input_image`.
The client keeps conversation history locally and does not use
`previous_response_id`, hosted tools or background responses. It uses no
ambient proxy, redirects, HTTP retries or implicit authentication.
A local [llama-server](#llama-server-chat-completions) uses Chat Completions. Other serving dialects remain future adapters.

## Identity and settings

`inspect_endpoint` reads `/props` and `/v1/status` under a bounded deadline.
Strata also supplies `/settings`; Basalt 0.4.1 has no such route and its lock
records `shared_settings: null`. `ModelLock` freezes model/path, engine version, actual template hash and
capabilities, context, generation defaults and shared settings. Before every POST,
`Client` rechecks these and the process start identity. Strata refuses any
in-flight request. Basalt permits an occupied peer slot and refuses a full
endpoint. The caller must retain the external owner lease. The profile limits
how many clients can share one loaded model. The owner holds the exclusive
host lock against other serving runtimes.

The caller also supplies `HostIdentity`: backend, quantization, executable hash,
artifact-manifest hash, launch-configuration hash, Responses-source hash and, for
Strata, server-release manifest hash. This is an attestation by the owner, not a
fact established by deserializing JSON or reading HTTP metadata. Verify weights,
packs/tokenizer, executable and actual launch arguments/environment before
lending the endpoint. Bind drafting, KV
format, PLE placement, route approximations and other engine flags through that
configuration identity. Refuse a changed identity instead of refreshing a lock
while resuming a conversation. The complete lock fingerprint becomes the
conversation's `model` digest.

The reviewed source profile is Strata engine 0.1.57 / 0.1.58 with
`serve/responses.py` SHA-256
`aba98b4aba933fe55cf699985add2e1014a66dacb55ed768ca9aa404c3fcb29b`.
Both installed copies had these bytes. Framework HIP and Bird CUDA have now
passed the live tool/follow-up and cancellation smoke with DFlash2 enabled.
A newer source/version needs review and new evidence.

Each Strata lock also pins the complete server release for its engine version.
`server_release_manifest_sha256` is the digest of every file in the release
directory the API server runs from, by path inside the release. Symlinks are
recorded as links, and `__pycache__` directories are left out because Python
writes them at runtime. Validation accepts only these reviewed pairs:

| Engine | Files | Symlinks | Manifest SHA-256 |
| --- | --- | --- | --- |
| 0.1.57 | 6,169 | 1,047 | `0e18282520906d8c01153ea0f6cf14fc2746847d06bf9ed5b96ae63f1a294797` |
| 0.1.58 | 6,176 | 1,047 | `f49826e2c75d33790f0bce86651e740c0b40fe34c9e63e31b1134155e79466b6` |
| 0.1.73 (`control/0.1.78`) | 5,437 | 1,047 | `a293c5e6ee062bad323ac9646a016fda57bc8d5a9c0a43f3ade30150b29b1277` |
| 0.1.73 (`terminal/0.1.79`) | 5,443 | 1,047 | `6a0a0491f659ad4bb75a68cc692ae3b23af7f47bed95780f74f496cce9c26dd3` |
| 0.1.79 (`terminal/0.1.79`, `strata-q4-lite`) | 5,443 | 1,047 | `6a0a0491f659ad4bb75a68cc692ae3b23af7f47bed95780f74f496cce9c26dd3` |

The engine component's own libraries and kernels, the running API server process
and stale bytecode caches remain unchecked; see #235.

`framework-strata-gyro-m-fast-v2.lock.json` and
`bird-strata-gyro-m-fast-v2.lock.json` are their v1 locks with this field added,
and the presets use them. A Strata lock
without the field no longer validates. A v2 lock requires everything its v1 lock
did, so a conversation saved under the v1 fingerprint resumes under that saved
binding (`ModelLock::earlier_fingerprint`); new conversations take the v2
fingerprint. The drafting-off `framework-strata-gyro-m-v1.lock.json` stays as the
record of the 2026-11-13 result and has no successor.

Basalt schema-2 locks additionally bind `service: basalt` and slot count (1–4).
The reviewed CUDA Basalt runtimes are:

| Engine | `bin/basalt` SHA-256 | `serve/api/responses.py` SHA-256 |
| --- | --- | --- |
| 0.4.1 | `5a15f95f8bf41fbd61c8e7299910d08049243eb32b26699b0b7a6f7976ad92e8` | `c1ba29dd88ac98f052b34e75de46106737a559871c75eb565fb852930e7bcf23` |
| 0.7.3 | `f68650d11dade472a1214d088317205b3f1526a61160388fab43bdf06055e5ce` | `869bb3b514a2a61d8acc3555f3a6fb9d9ef3db5a41be0af4bdd6d94fbfad3a7d` |
| 0.8.0 | `1fdb5f84289a67e703add4ab7c04630fc7b9697ef357ea162d9eea73a41d8e19` | `bf417297616e98fc66aa33ef2bea5bc6140f82495daa0142d5f4871880c0288c` |
| 0.9.0 | `6e9f3faa09e02a6a82585713fab0e3370f6ace1e75219c24dd49dfcf05dfecd2` | `f63d3dabcbff6cec90c8c3a30a5fc3b21f9d60d2e9ae66217cf1fd83c2715cda` |
| 0.10.0 | `9f9d68c2c240eda08e487700414e8cc1d847e246f4e3be6ff6a292a618785fc7` | `394598e2fb639fb743fa86d9b2b456922ef7ecafa8959c23ee19a941fb78b43e` |
| 0.11.0 | `a800521d84f2d1353120210d5892ebb39d31cfc3e5059e9d5976f3b122c44eb7` | `5c4cd9f18328e0b78db172ff18bf5a952b4b734670e38f436ec7a22325c42e9a` |
| 0.12.0 | `9bf8138d9216e973a76b739c3573ffb35cc3cf8d735a8dc83ed98833f53a20e5` | `cb53cad95001e6a76f2ad123a972d40e8333dd21bc7b4b4b6e3b76698fd33931` |

On Bird, `bird-basalt-glimmer15-v3.lock.json` and
`bird-basalt-mistral5-nano-v4.lock.json` pin Basalt 0.12.0. Both record four
slots, a 262,144-token context, the server's advertised vision capability and
the reasoning efforts that its template accepts. The model packs, templates and
sampling settings match the 0.11.0 profiles. Start a new session when changing
locks.

The host verifier checks the API process, its CUDA child, selected GPU, complete
model pack, serving Python/templates and launch configuration before lending it.
`bird-basalt-iq4-v1.lock.json` and `bird-basalt-nvfp4-v1.lock.json` freeze the
Basalt 0.4.1 PRO 5000 profiles; `bird-basalt-iq4-v2.lock.json` (two slots) and
`bird-basalt-nvfp4-v2.lock.json` (three engine slots, up to two clients) freeze
the Basalt 0.7.3 profiles with 163,840-token context and MTP8. Basalt requests
explicitly disable relaxed drafting. Existing schema-1 Strata fingerprints
remain unchanged.

Sampler settings are explicit on every request: temperature, top-p/top-k/min-p,
repetition/presence/frequency penalties, penalty window and the controller's seed.
Work and summary requests can select different thinking efforts. The adapter
passes `none`, `low`, `medium`, `high` or `xhigh`; the selected model template
determines their meaning. The initial lock uses medium for work and none for
summaries. A reasoning budget is not manufactured from the output allocation.

## Streaming, failures and accounting

The decoder validates SSE sequence, response/item identities, output order and
terminal consistency. Text, reasoning and function arguments assemble separately.
Only complete function items with object-valued JSON arguments become executable
calls. IDs survive the tool-result round trip; reasoning is returned as a
`reasoning_text` input item rather than being silently discarded.

`events()` provides a bounded channel. Drain it concurrently with `complete`.
`StreamEvent::controller_chunk` exposes compact text/reasoning/argument deltas for
the controller; keep full events separately when diagnostic evidence is needed.
Raw SSE snapshots are intentionally not charged as repeated generated text.
If using `Decoder` directly, drain `take_events` after each `push`, even after an
error: valid frames before a malformed frame in the same read remain available.

Local limits bound metadata, encoded input, SSE frames, received bytes, assembled
output and event count. Cancellation and absolute deadlines cover metadata,
headers, stream reads and blocked event consumers. `CallResult` retains partial
items and distinguishes not-dispatched, uncertain and terminal-observed states.
None of these is remote termination authority. Closing a connection cancels local
work; the server owner must observe/stop its own invocation and finish cleanup.
The adapter never retries a possibly dispatched request.

Only terminal usage can settle generated tokens. Missing usage remains `None`,
including after disconnect/cancellation. Malformed tool arguments with validated
terminal usage map to `ModelParseError` with the measured count; shared controller
policy decides whether another bounded attempt is allowed. A length-limited
response preserves usage and partial text but supplies no executable calls.

## llama-server Chat Completions

llama.cpp's `llama-server`, built on the workstation, serves small GGUF models
for tool-calling experiments without Strata or Basalt. The reviewed release is
v1.0.0, commit `b1b770d90d94cad9e9ea5b993bdbc383a522fb28`, built for CPU only.
The launcher's local owner starts one single-slot loopback server per session;
see [local llama-server profiles](rust-chat-launcher.md#local-llama-server-profiles).

`inspect_endpoint` treats a server whose `/props` `build_info` names neither
Strata nor Basalt as llama-server, and reads its `/slots` and `/v1/models` too.
Only a loaded, awake, single-slot, text-only server qualifies, with read-only
properties, its slots endpoint on and one listed model whose context matches.
Schema-3 locks bind `service: llama_server`, the model alias, `build_info` as
the engine, the context, the template's hash and capabilities and the default
generation settings. A `server` object freezes the other stable `/props` fields
and the model's `/v1/models` metadata, and `shared_settings` is null. The
template is the one the server serves: the GGUF's own, or a reviewed file that
the launcher profile names.

llama-server reports no start time. Its `/props` `media_marker` is random for
each process, and `Inspection.instance` carries it as `Instance::Marker`. The
client binds to the first marker it sees, and before each request refuses
another marker, a changed identity or an active slot. The `LLAMA_MEDIA_MARKER`
environment variable would pin the marker, so the owner starts the server with
an empty environment, which the launch configuration digest covers.

Each host builds its own binary, so a lock holds that binary's digest rather
than a reviewed one. The host identity binds the build instead: backend `cpu`,
`source_commit`, which must be a reviewed release whose short hash ends
`build_info`, and `build_manifest_sha256`, the digest of the runtime's
`BUILD.json` record of the commit, CMake options, toolchain, linked libraries
and binary digest. The verifier refuses GPU `GGML_*` options and reads the
quantization from the GGUF header. There is no Responses source or server
release to hash.

Requests go to `/v1/chat/completions` with the complete history, streaming with
usage, the output limit, every sampler setting under llama-server's names and
the controller's seed. llama-server's penalties count the prompt's last
`penalty_last_n` tokens as well as generated ones, so they also weigh the latest
tool result. `reasoning_format: deepseek` separates reasoning from the
answer, and reasoning goes back as `reasoning_content`. Thinking is `on` or
`none`, sent as the template's `enable_thinking`. Before dispatch, the encoder
refuses what llama-server would quietly change: a trailing assistant message,
which it would continue as a prefill; the maximum seed, which asks it for a
random one; a developer message; and tools that the locked template can't
render, which it would drop.

The encoder writes tools in their usual key order, because llama-server renders
a schema's keys in the order they arrive, and small models such as LFM2.5-350M
misread sorted ones, which put `additionalProperties` first and `type` last. A
tool lists `type` and then `function`; a function, `name`, `description` and
`parameters`; and a schema, `type`, `description`, `properties` and `required`,
then its other keywords. Other keys, property names and the rest of the body
stay sorted, as in Responses requests.

The decoder accepts v1.0.0's stream strictly: an optional role chunk, one-field
deltas, a finish chunk, a usage chunk with timings, then `[DONE]`. Calls execute
only after `[DONE]`, when the finish reason is `tool_calls` and every call's
arguments parse as a JSON object: llama-server's lenient parser also reports
`tool_calls` for arguments that the length limit cut off. A streamed error ends
the call. The one for model output that doesn't match the template's format
becomes a tool-parse failure, which the controller may retry; the text itself is
only in the server's log. A rejected request keeps llama-server's explanation,
as in `Chat Completions HTTP 400 Bad Request (…); not replayed`. Usage, cached
input tokens and timings come only from the usage chunk, and reasoning tokens
stay unknown.

## CPU checks

```sh
cargo test -p playtime-strata --locked
```

The fixtures cover byte-fragmented UTF-8/SSE, reasoning and multiple calls,
stateless follow-up encoding, sorted tool keys, malformed/incomplete calls,
unknown/contradictory usage, identity changes, byte/event limits, partial
evidence, HTTP failure, disconnect, cancellation, deadlines and consumer
backpressure. `tests/llama.rs` covers Chat Completions: a byte-fragmented round
trip and its follow-up encoding, sampler names, the tools' key order, thinking
by purpose, refused requests and locks, length-limited and unparsed calls,
streamed errors, stream violations, and over HTTP the marker binding and
refusals of a changed, busy or pinned server. Their provenance is in
[the fixture README](../crates/playtime-strata/tests/README.md). They launch no
inference server, GPU workload or workshop. Run the repository-wide Rust and
frozen Python checks as well.

## Archived experiment worker (#233)

The packaged experiment worker also reaches Strata, for the archived live smoke
and memento recipes. `Profile::freeze_strata_live` freezes a `LiveModel::Strata`
record: the reviewed lock by name, the request settings (the lock's own) and what
the daemon's hold verified, namely the launcher profile, the loopback endpoint the
hold lent, the server process's `started` value and the verifier report, whose
host identity must be the lock's. `Profile::freeze_strata_recipe` and
`Profile::freeze_strata_definition` freeze the same record for a catalog or saved
recipe, whose request settings are the recipe's sampling over the lock's; see
[recipes on a Strata target](rust-recipes.md#on-a-strata-target). The worker
build compiles the reviewed locks it runs, now `framework-strata-gyro-m-fast-v2`,
a copy of the `models/` lock that a test keeps equal. Validation refreezes the
record, so another lock, other settings or a host that doesn't match the lock is
refused, and a run whose context budget exceeds the lock's context doesn't
freeze. Archived Ollama models have no `provider` field and keep their bytes. The
daemon freezes these profiles on a
[Strata target](rust-inference-targets.md#strata-targets), from the hold it takes
for the run, and the host record keeps that target, whose profile must be the
host's. Continuous profiles refuse Strata for now.

The worker binds its client to the frozen `started` value with
`Client::with_server_start`, so even its first check refuses another server
process. It checks the server at startup, before Begin, at each session start and
before each request, and refuses a busy one. As in the chat driver, a request
whose outcome is uncertain fences the port: nothing more is sent, not even a
check. A request whose terminal event arrived, including a tool-parse failure the
controller retries, doesn't.

Streamed deltas reach the controller as `model_chunk` records while the request
runs. They're coalesced like Ollama's native records, into at most one chunk
every half second or 16 KiB of text. Each `strata_deltas` chunk carries a
`message` with `thinking` and `content`, the shape the workbench and the trace
already render, then the function-call argument deltas by item and name, and
its delta count. After every request one `strata_call` chunk records the remote
state (`not_dispatched`, `uncertain` or `terminal_observed`), the event count,
received bytes, the latency the worker observed and, when it arrived, the
terminal event. That event keeps its status, usage, timings and errors as sent;
each output item keeps its identity and a `text_bytes` size, but not the text,
which the response record already holds and which would otherwise count twice
against the response's 4 MiB budget. Strata reports none of Ollama's durations,
so the run's contention summary stays unknown.

`cargo test -p playtime-worker --locked` runs the worker against a scripted
loopback server, [`server.rs`](../crates/playtime-strata/tests/support/server.rs), on its own threads because the
driver under test is synchronous. Its metadata produces the synthetic
`fixture-strata-gyro-m` lock, which only the runner's `strata-fixture` feature
compiles: the worker enables it for its tests, and it stays out of the profile
digest. The tests cover a two-session run, a restarted server at a session
start, refusals before Begin, a cut stream, missing usage, partial output
committed during a slow response, the fence after cancellation or a deadline,
and a retried tool-parse failure.

## Live smoke

First acquire an idle target through its existing host session helper; do not
stop or attach to another user's active conversation. Keep that helper's
heartbeat alive. Its exclusive lock and restoration rules remain authoritative.
The examples never start/stop SSH, Strata, Ollama or power settings themselves.
Run only one live model test at a time.

Hash and record the owner's actual artifacts/configuration separately. Supply a
JSON evidence file containing a `host` object with the `HostIdentity` fields.
On a held host, `verify-strata-host.py SESSION --discover` writes one without
publishing a hash cache, and lists the server release's full manifest for review.
Then inspect the owned endpoint and write a **new** lock:

```sh
cargo run -p playtime-strata --example inspect-lock --locked -- \
  http://127.0.0.1:18080/v1 /absolute/host-evidence.json /absolute/new-lock.json
cargo run -p playtime-strata --example workshop-smoke --locked -- \
  http://127.0.0.1:18080/v1 /absolute/new-lock.json \
  environments/general.lock.json /absolute/new-evidence-directory
```

A local llama-server profile has no remote helper. Build the reviewed release
into the profile's runtime directory, with its `BUILD.json` beside
`bin/llama-server`, add the profile's `llama` preset entry, and start the owner
with `python3 -I scripts/chat/llama-session.py PROFILE --port PORT`. Write a
line to its stdin at least every 10 seconds; EOF stops the server. After its
`GYRO_READY` line, run the verifier with `--discover` on the session directory
the owner names on stderr, then `inspect-lock`, which writes llama-server locks
with thinking off and its default sampling. A lock may take its model card's
sampling instead, as the small-model locks do; compare both in smoke batches.
Check a new lock through the launcher's `--hold` before committing it, and run
the smoke on the endpoint that the hold lends.

The smoke requires the existing locked image and local rootful Linux Docker
socket. It creates a private evidence directory, commits resource ownership,
prepares a random file in an isolated uid-1000 workshop, and asks the model to read
and return it. At least two model requests and one real tool call must finish
successfully. The controller allows 240 seconds total, 90 seconds per inference,
512 tokens per call and 2,048 generated tokens per turn. Its same chat admission,
streaming accounting, tool dispatch, saved-session and cleanup paths are used.
This short smoke does not force or qualify live compaction.

A separate request is then cancelled after its first observed delta, with a
90-second absolute bound. The example records local cancellation and uncertain
remote state. Independently record `/v1/status` and `/slots` idle observations,
close the owned helper's input, and retain its server-stop/restoration result.
The gate does not grant authority to terminate unrelated processes. Retain
failed attempts in separate directories.

This is a developer gate, not the interactive driver: it has a fixed task and a
disposable workspace, and it does not implement console input, SIGINT policy,
an editable project workspace or automatic remote reconciliation. A persistence
failure leaves the session fenced and runs outer owned-workshop cleanup. Docker's
absolute lifetime and the model task's deadline continue independently of fsync.
The separate [project console](rust-chat-console.md) now supplies an async driver
and editable project tools for #210. Launcher-managed startup remains in
codex-launcher #14.

## Recorded Framework result (2026-11-13)

[The saved report](../experiments/strata-adapter/2026-11-13-framework-smoke.json)
and [model lock](../models/framework-strata-gyro-m-v1.lock.json) identify the
qualified target: Gyro-M TQ2_0, HIP engine 0.1.58, context 163,840, int8 KV,
drafting off, PLE in RAM and route approximations disabled.

The live turn used two model requests and one `read_file` call, finished in
9.701 seconds, and accounted for 141 generated tokens with no unknown requests.
Strata reported decode rates of 28.2 and 28.1 tokens/second for those two short
requests. This is a transport smoke, not a sustained performance or quality
benchmark. Cancellation preserved partial output and unknown usage; later status
showed zero in-flight requests and an idle slot. Workshop resources were confirmed
absent, the owned server stopped, and the helper restored Ollama successfully.

The initial Bird startup check reported its RTX 3090 unavailable to the NVIDIA
driver, so that attempt did not run CUDA inference. A later retry on the same
date found both GPUs and passed the fast-profile smoke below. No reboot or GPU
repair was performed by these tests. Later project-console evidence is recorded
in the [console guide](rust-chat-console.md#framework-fast-profile-smoke-november-13).

## Preferred fast profiles (2026-11-13)

Use `framework-gyro-m-fast` for the Framework pilot and `bird-gyro-m-fast` for
Bird's initial harness work, per the user's preference. These are the existing
host-owned presets with DFlash2 enabled and medium work thinking. Framework
allocates 163,840 context tokens; Bird allocates 131,072. Keep these distinct
from the earlier drafting-off lock and use a new saved conversation when the
model lock/settings change. The non-fast preset remains available for comparison.

The [Framework fast report](../experiments/strata-adapter/2026-11-13-framework-fast-smoke.json)
and [lock](../models/framework-strata-gyro-m-fast-v1.lock.json) identify HIP
engine 0.1.58 and the actual DFlash2 pack/arguments. Its two model calls and one
real `read_file` call finished in 6.135 seconds with 113 generated tokens and
complete usage accounting. Reported decode rates were 50.1 and 63.7 tokens/second,
compared with 28.2 and 28.1 in the earlier drafting-off smoke. Cancellation passed,
the server was observed idle, owned workshop resources were removed, and the
helper stopped its server and restored Ollama.

The [Bird fast report](../experiments/strata-adapter/2026-11-13-bird-fast-smoke.json)
and [lock](../models/bird-strata-gyro-m-fast-v1.lock.json) record CUDA engine
0.1.57, both the RTX 4090 and RTX 3090 loaded, and the actual drafter arguments
and file hashes. Its two model calls and one real `read_file` call finished in
3.536 seconds with 118 generated tokens and complete usage accounting. Reported
decode rates were 131.5 and 197.8 tokens/second. Cancellation passed, the server
was observed idle, owned workshop resources were removed, and the helper stopped
its server, restored the original 450/420 W limits and restarted idle Ollama.

These short, sampled responses use different generated text and random file
contents. Their timing is integration evidence, not a controlled speedup ratio,
a populated-context test or an accuracy comparison.

Basalt 0.4.1 reports `activity.in_flight` as a busy flag plus queued requests.
Admission therefore also reads `/slots`, validates IDs/context/count and boolean
processing states, and counts active slots. Missing or malformed slot metadata
rejects dispatch; a two-busy-slot regression keeps the status busy flag at one.

## Local llama-server result (2026-11-25)

[The saved report](../experiments/strata-adapter/2026-11-25-local-llama-qwen3-1.7b-smoke.json)
and [lock](../models/local-llama-qwen3-1.7b-v1.lock.json) identify Qwen3-1.7B
Q4_K_M on llama-server v1.0.0, on CPU with 8 threads, one 40,960-token slot and
thinking off. Through the launcher's hold, the smoke's two model calls and one
real `read_file` call finished in 5.412 seconds with 74 generated tokens and
complete usage accounting. Reported decode rates were 35.4 and 28.8
tokens/second. Cancellation passed, the slot was observed idle, owned workshop
resources were removed, and after the release the owner stopped its server and
exited 0. The first verification hashed the 1.36 GB model; later ones reused
that hash.

With thinking on, 3 of 5 smokes under one hold passed, in 12–16 seconds, and an
earlier smoke failed. In each failure the model wrote its answer inside a
`<think>` block that it never closed. llama-server reported all of it as
reasoning, and the controller stopped the turn as `invalid_completion` because
the final reply had no answer content. A replay without reasoning extraction
showed the raw text. With thinking off, 5 of 5 passed in about 4 seconds, so
llama-server locks start with thinking off, and thinking would need its own
lock.

The launcher's console also finished a file-reading turn and a file-writing turn
on this profile, in 3.5 and 2.5 seconds. The Codex prompt, then the default,
doesn't fit this context under the console's byte-counted first-turn check, so
both ran with `--agent-prompt minimal --tokens-per-call 4096`. This is a
transport smoke on short prompts, not an accuracy or performance benchmark, and
a CPU smoke qualifies no GPU backend.

## Small-model results (2026-11-25)

[The saved report](../experiments/strata-adapter/2026-11-25-local-llama-small-models.json)
covers Qwen3.5-0.8B and LFM2.5-350M, both Q8_0, on the same build with 8
threads, one slot and thinking off. Each smoke batch ran under one launcher
hold, one model at a time, while other work kept the load average between 2 and
21. The smoke's first prompt and seed never change, so its first call repeats
from smoke to smoke, and only the probe's contents vary.

[The Qwen3.5-0.8B lock](../models/local-llama-qwen3.5-0.8b-v1.lock.json) uses
the model's native 262,144-token context. With `inspect-lock`'s default
sampling, 5 of 10 smokes passed. Each failure read the probe, overwrote it with
`write_file` although the request forbade changes, then read it again on every
call until the turn's 2,048 tokens ran out. The model card's settings for
non-thinking text tasks, temperature 1.0, top-p 1.0, top-k 20 and presence
penalty 2.0, passed 10 of 10 in 2.7–3.8 seconds, so the lock uses them. Each
follow-up call reused 603 cached tokens and evaluated about 60 new ones, and
decoding ran at 52–60 tokens/second. In the console, with `--agent-prompt
minimal --tokens-per-call 4096`, the read turn finished in 2.8 seconds, and the
write turn, which read the file back, in 3.5. This context also fits the Codex
prompt, then the default. With it, the write turn took 2.5 seconds, and the
read turn answered correctly in 11.3, but only after rewriting `notes.txt`
twice, the second time with its original bytes.

[The LFM2.5-350M lock](../models/local-llama-lfm2.5-350m-v1.lock.json) uses the
model card's 32,768-token context and its sampling, temperature 0.1, top-k 50
and repetition penalty 1.05, with LiquidAI's fixed template; see
[local llama-server profiles](rust-chat-launcher.md#local-llama-server-profiles).
It passed no smoke. In all 12, with either sampling, and in the console, the
model answered without calling a tool, saying that `read_file` takes no
parameters or that the request gave no path. Playtime serializes JSON with
sorted keys, so each tool schema lists `additionalProperties` first and `type`
last. llama-server rebuilds each tool's wrapper in a fixed order, `type`,
`name`, `description` and then `parameters`, but it keeps each schema's keys in
the order they were sent, so the model reads them in that order. Replayed over
eight seeds, the smoke's first request drew a `read_file` call 2 times with the
default sampling and 0 times with the card's. With each schema's `type`,
`properties` and `required` first, as tool definitions are usually written, it
drew 5 and 8. Through a proxy that reordered the schemas that way, the
conversations of all 10 smokes passed, in about 2 seconds, with either
sampling. The proxy delivered each response whole, so their cancellation steps
don't count. Decoding ran at 120–160 tokens/second. The encoder now writes tools
in that order; see [the tool order results](#tool-order-results-2026-11-26).

Both models keep recurrent state, so llama-server can resume a prompt only from
its live state or a saved checkpoint, and it saves one a few tokens before each
prompt's end. A tool loop's next prompt extends the last one, so at
llama-server's default batch size, LFM2.5's follow-up calls reused 391 of about
455 prompt tokens, and Qwen3.5's continued from the live state. These are
smokes on short prompts, not accuracy or performance benchmarks, and a CPU smoke
qualifies no GPU backend.

## Tool order results (2026-11-26)

With tools in their usual key order, the committed locks' workshop smokes passed
10 of 10 for LFM2.5-350M, which had passed none of 12 with sorted keys. Its
conversations took 2.0–2.1 seconds, decoding at 137–152 tokens/second. A relay
in front of llama-server captured one smoke's first request, and
`/apply-template` rendered its schemas with `type` first. Qwen3-1.7B passed 10
of 10, and Qwen3.5-0.8B 8 of 10. Each Qwen3.5 failure called `read_file`
correctly, then garbled the nonce in its answer: one dropped a letter and
changed its case, and the other called the file empty. Its lock's presence
penalty of 2.0 also counts the tool result, so it penalizes copying the nonce.
Under one hold, 20 Qwen3.5 smokes with the usual order then passed 20, and 20
with the old sorted order passed 19, failing the same way, so these batches show
no difference between the orders. Other work on the workstation raised the load
average from about 3 to 21 during them, which slowed some calls.

In the console, through the launcher with no options, Qwen3-1.7B answered the
read task correctly in 3.8 seconds. LFM2.5 completed the write task in a
reopened conversation. Asked "What is the launch code in notes.txt?", with or
without `/work/`, it answered without a tool, saying its tools can't read files.
Asked "Read /work/notes.txt and tell me the launch code.", it read the file and
answered in 1.6 seconds. The
[report](../experiments/strata-adapter/2026-11-26-local-llama-tool-order.json)
has every attempt.
