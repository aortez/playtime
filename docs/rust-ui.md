# Native workbench

`playtime-ui` is the Linux egui/eframe workbench for the public HTTP API. It uses
the shared client with the production daemon or an explicitly labeled fixture.
The backend prepares bounded data outside rendering; the view model owns user
selection, pending mutations, and stale-reply checks.

For normal use, [go.sh](rust-mvp.md#run-it) builds and opens the workbench against
the daemon. The service and Docker/live run-and-view gates in
[development](development.md) exercise its backend and widgets against the real
daemon.

## Recipe authoring

A service with `recipe_authoring_v1` enables **Clone recipe** and **Edit recipe**.
The editor changes the name, prompt, versioned harness selection, registered model
selection, supported model settings and, with `recipe_seed_files_v1`, seed files.
Whole-run budgets and protocol stay read-only. Model settings include
reasoning, sampling, context capacity and ordinary-response/handoff caps; reset
buttons restore values from when editing began and changes remain visible. Save creates an immutable revision and refreshes its execution preview.
**Refresh recipes** updates listed heads without replacing the selected execution
revision. Save receipts have their own recovery controls and persist across UI
restarts; unsaved text does not. Editing remains available when execution preview
reports unavailable Docker or Ollama. See [saved recipes](rust-recipes.md#saved-recipes-and-prompt-editing).

The **Seed files** section keeps the source files, starts empty, or uses uploaded
files. **Add files…** opens the desktop file chooser through the XDG portal (the
`rfd` crate, which loads the system's libdbus at run time), or zenity's where no
portal answers; the path field covers systems with neither. The backend reads and
hashes each file off the render thread, and a reply for a discarded draft is
ignored. A name that is already listed waits for **Replace** or **Skip**, and the
editor checks the counts and sizes before saving. The saved definition and preview
state where the files came from, and the run archive records it. See
[seed files in saved recipes](rust-recipes.md#seed-files-in-saved-recipes).

Reviewed editor views: [wide](../crates/playtime-ui/tests/snapshots/recipe-editor.png)
and [narrow](../crates/playtime-ui/tests/snapshots/recipe-editor-narrow.png).
The model settings form has separate [wide](../crates/playtime-ui/tests/snapshots/model-settings.png)
and [narrow](../crates/playtime-ui/tests/snapshots/model-settings-narrow.png) views.
The seed-file section with uploaded files, an unreadable file and a repeated name
has [wide](../crates/playtime-ui/tests/snapshots/seed-files.png) and
[narrow](../crates/playtime-ui/tests/snapshots/seed-files-narrow.png) views.

## Installed model browser

With a configured Ollama endpoint, choose **Models** in the connection bar.
**Refresh installed models** reads a bounded inventory; choose an exact model
name to inspect its digest, definition fingerprint and capability evidence.
Equal-digest aliases are labeled. Installed state and advisory loaded state are
separate, and loaded does not imply GPU fit. Unknown reasoning/context support
stays unknown; remote/cloud models are rejected.

The browser never changes the recipe or its execution identity. Use the recipe
editor to select a registered identity. A selected recipe model
that is absent remains visibly missing, without a fallback. An inspection that
disproves the cached inventory marks it stale until an explicit inventory refresh.
Metadata failures retain stale inventory with an explicit notice and timestamp. Refresh, close and
reconnect supersede pending replies; work runs outside rendering and observation
continues independently. Reopening refreshes; there is no background polling.

Reviewed views: [wide](../crates/playtime-ui/tests/snapshots/model-browser.png),
[narrow](../crates/playtime-ui/tests/snapshots/model-browser-narrow.png),
[missing selection](../crates/playtime-ui/tests/snapshots/model-browser-missing.png),
[removed after refresh](../crates/playtime-ui/tests/snapshots/model-browser-removed.png),
and [unavailable metadata](../crates/playtime-ui/tests/snapshots/model-browser-offline.png).
See the [metadata API contract](rust-http-api.md#read-only-ollama-model-discovery).

## Register and read model identities

With `model_registration_v1`, open **Models → Installed models**, select the exact
name and review its digest, backend version, definition fingerprint and capability
evidence. **Register model** explicitly saves that identity after re-inspection.
Registration does not save or launch a recipe, and unknown compatibility stays
unknown. Existing recipes continue using their frozen locks until an explicit
selection is saved in a new revision.

**Registered models** lists immutable identities and opens their frozen definition.
It remains available without an Ollama endpoint or ready workshop. Large definitions
use 24 KiB source pages prepared outside rendering. Refreshing installed metadata
never edits saved records. There is no automatic deletion or garbage collection.

Pending registration receipts have separate **Look up registration** and
**Retry same registration** controls. A lost reply or failed local acknowledgment
keeps new registration disabled until the original request is resolved. Reconnect
can rediscover receipts; an in-flight mutation and receipt scans share a gate so an
early empty scan cannot allow a replacement request. Closing the model browser or
refreshing installed metadata does not abort registration. Acceptance preserves the
current recipe, unsaved draft, preview and run selection.

Reviewed views: [register](../crates/playtime-ui/tests/snapshots/model-register.png),
[narrow registration](../crates/playtime-ui/tests/snapshots/model-register-narrow.png),
[offline readback](../crates/playtime-ui/tests/snapshots/model-registered.png),
[narrow readback](../crates/playtime-ui/tests/snapshots/model-registered-narrow.png),
[frozen source](../crates/playtime-ui/tests/snapshots/model-registered-source-narrow.png),
and [pending receipt](../crates/playtime-ui/tests/snapshots/model-registration-pending.png).
See the [registration API](rust-http-api.md#explicit-model-registration).

## Choose a registered model in a recipe

With `recipe_model_selection_v1`, open **Clone recipe** or **Edit recipe**, then
choose **Registered model**. **Refresh recipe model choices** reads stored
identities even when Ollama is offline. The picker shows registration IDs, so
registrations with the same name stay distinguishable. Refresh does not replace a
selected draft identity.

Switching preserves settings and unfinished input. Unsupported reasoning is
shown unchanged and prevents saving until explicitly corrected. **Reset model**
restores only the entry selection; **Reset model settings** restores both the
entry selection and its settings. The model's digest and capability evidence stay
visible above the settings. See the [authoring contract](rust-recipes.md#registered-model-selection).

Services advertising `recipe_model_execution_v1` can preview and launch reviewed
selected identities. The preview includes the registration, capability provenance
and definition fingerprint. Save first, then preview to check current availability;
unavailable or changed models keep launch disabled. Older services still show the
authoring-only limitation. Existing recipes retain their locked model behavior.

Reviewed synthetic views: [unsupported reasoning](../crates/playtime-ui/tests/snapshots/recipe-model-invalid.png),
[narrow](../crates/playtime-ui/tests/snapshots/recipe-model-invalid-narrow.png),
[picker](../crates/playtime-ui/tests/snapshots/recipe-model-menu-narrow.png), and
[corrected settings](../crates/playtime-ui/tests/snapshots/recipe-model-corrected.png).

## Frozen preview and file inspection

The launcher groups its frozen preview into Prompt, Run limits, Model, Workshop,
and Seed files. Model settings and host identity, workshop resources, all controller
limits, and named seeds come from the selected preview, prepared outside rendering.
Absent metadata says unavailable; a fixture or scripted adapter says that it does
not perform inference/tool execution. Zero retries stays zero. Seed names and UTF-8
byte sizes come from the frozen recipe map, with at most 64 names shown. Contents
and full identities remain in the paged **Details · full frozen preview** source.
**Protocol** and **Workshop inventory** expand as wrapped text. Prompt, protocol
and inventory excerpts are bounded to 4 KiB each; source uses 24 KiB pages so
expanded excerpts cannot consume the frame text budget and hide source bytes. Launch still sends
the exact frozen revision, regardless of these display summaries.

The connection bar keeps backend kind and endpoint visible; **Backend details**
contains its description. Run rows lead with recipe name (or execution recipe ID
when its catalog entry is unavailable), recorded admission time labeled UTC, and
a secondary run ID. When a run names a recipe the list lacks, as a run launched
after the list was read does, the workbench asks for the recipe list again, once
per recipe. Run state has its own untruncated line, so a long recipe name cannot
hide `needs release`, including at the minimum sidebar width. This does not
infer the start of model execution. Under the state, an ended run's row says
how it ended, what it charged and how cleanup went, such as `wall limit ·
173,191 tokens · cleanup complete`; a run still going shows its tokens charged
so far. These come from the run view, so they need no history.

The Files inspector offers **Open image** or **Open file**, with readable size and
file kind. Each available file's **Details** contains the full name, exact byte size,
recorded kind, digest and opaque artifact ID. An opened file leads with its name,
readable size and **Close file**; opening it, or one of its pages, scrolls the
inspector there once the content arrives. Text reads as plain text in a framed
block, so an HTML file shows its markup. A file over 24 KiB pages, with its byte
range and **Previous file page**/**Next file page** above the text, where each
page opens. Pages break at character boundaries, and paging back never skips a
byte. Record source also pages by 24 KiB, with **Previous source page** and
**Next source page** below the text. The run's JSON under Details, read-mode text
and the memory diff page by 24 KiB too, each with its byte range and its own
Previous and Next buttons above the text. The inspector and the timeline share
each frame's 64 KiB text budget: the inspector keeps at most 40 KiB of it and the
timeline the rest, whichever draws first (the narrow layout's drawer draws after
the timeline). An open file draws below the tab's own text, so beside a source
page it shows only what is left of the inspector's share; its byte range and
buttons then follow the part shown, so paging skips no byte. Opening, source
pagination and verified downloads retain their original artifact selection and
stale-reply checks.

Before archive anchors exist, the timeline says **Waiting for archive publication**.
Observation reads that receive `evidence_not_ready` retry the same run/cursor within
the existing 60-second budget; they do not label a healthy connection as reconnecting.
A transport failure still shows reconnecting, even if it follows an archive wait.
Concurrent reads cannot clear one another's active waiting state. Success clears it;
selection/reconnect invalidate old replies, and budget/fatal errors remain visible.

Reviewed synthetic live-profile metadata: [preview](../crates/playtime-ui/tests/snapshots/live-preview.png),
[narrow preview](../crates/playtime-ui/tests/snapshots/live-preview-narrow.png),
[expanded protocol and inventory](../crates/playtime-ui/tests/snapshots/live-preview-details.png),
and [narrow file inspector](../crates/playtime-ui/tests/snapshots/files-narrow.png).
These fixtures render frozen example values without running inference or tools.

## Fixture and headless development

In separate terminals, with a new temporary fixture root:

```sh
cargo run --locked -p playtime-server --example api_fixture -- --root /tmp/playtime-ui-demo --listen 127.0.0.1:0 --lifetime-seconds 600
cargo run --locked -p playtime-ui -- --connection-file /tmp/playtime-ui-demo/.playtime/connection.json
```

The backend label explicitly says fixture replay. This exercises authentication,
HTTP, SSE and verified content, without workers, Docker, inference or a model.
The `playtime-test-support` fixture used by the process gate also simulates an
accepted launch whose HTTP reply is lost. For production, use the real daemon's
connection descriptor, such as
`/home/data2/playtime/root/.playtime/connection.json` with `go.sh` defaults.

To run the real workbench headlessly against the daemon's scripted simulation,
take screenshots and press controls by their accessible names, use
`./scripts/workbench-sandbox.sh start` and `scripts/workbench-drive.py`. Both keep
the display, D-Bus session and accessibility settings private to one directory.
See the [workbench playbook](../.claude/skills/run-workbench/SKILL.md).

Choose a recipe, review the frozen preview, then launch. The left pane contains
recent runs and unresolved launch receipts. The run list refreshes every 5
seconds and as soon as a launch is accepted. Lookup/retry retains the original
request and key. Failed recovery stays unresolved, including lookup 404/503,
invalid replies, rejected retries and local receipt errors. These failures do not
authorize a fresh launch; resolution requires a validated response for the
original request and a saved acknowledgment. A fresh launch that the service
refuses before admission (`run_busy` or `stale_preview`) has nothing to recover,
so its receipt is removed; a `run_busy` refusal names the run holding the slot.
The default Readable timeline groups observations by archived session and model
request identity, with each call's tools indented underneath it. Calls use their
recorded number and explicitly label forced handoff requests. Each tool remains
an independently virtualized block, including when a call has many tools or its
parent request has not loaded yet. Compact uses the same associations; Full keeps
the existing source-oriented ordering and sections.

Readable shows recorded thinking and response text, commands with exit status and
separate output/error fields, file operations with their requested/read content,
and submitted mementos with the requested finish flag. Short content is visible;
long sections start with a 512-byte excerpt. **Show more** expands a block to at
most 16 prepared sections, each bounded to 4 KiB. **Inspect source** pages exact
records and retained payloads for continuation. A cut section names its whole size
and offers **Read in full**, which opens that section's text in the Details
inspector, a page at a time, until **Close text**, **Inspect source** or another
run. The text comes from the transcript index; a record evicted from the payload
cache is read again from history first. A text still loading closes once its reply
can no longer arrive: after a later inspection, a reconnect or opening the
launcher, or when the read fails, which gives its reason. A page already shown
stays. Without a connection, Read in full asks for a reconnect. Session-trace
sections, and streamed text merged from several records until its final response,
have no single source, so they offer only source inspection. Model responses,
thinking, summaries, completion claims and mementos read as prose; commands,
output and data stay monospace. The proportional font falls back to the bundled
Hack font for characters it lacks, such as the non-breaking hyphen and arrows
that models write; the narrow no-break space, which Hack shows as a wide gap in
prose, is shown there as a no-break space; monospace text keeps it. Empty
sections disappear; missing fields, incomplete inference, not-dispatched actions
and upstream truncation stay explicit. A request with no result says it is
awaiting a recorded result while live, or has no recorded result after the run
ends. A call settled with unknown usage and no response, as the wall limit
leaves its last call, says it was cut off before a response and what its
settlement charged; a failure recorded after the settlement names itself. A
write result does not claim checkpoint publication, and a submitted memento does
not verify model claims.

Compact and Readable leave out the archive records that repeat observations
(`run_started`, `phase_changed`, `effect_intent`, `request_finished`,
`command_finished` and `session_ended`). Session, checkpoint and run-end records
remain concise markers. Unknown observations stay inspectable. Source IDs,
metadata and raw JSON are available through Details/Inspect source.

Timeline blocks size to their displayed content. A sparse cache retains at most
2,048 measured heights, with estimates for unmeasured blocks; only visible blocks
are laid out. Expansion, resize, late history and disclosure changes preserve the
reader's activity. Follow controls scrolling only; pausing it prevents later
records from moving the reader to the end.

A navigation row above the timeline holds the session chooser, a **Call** box
and a jump list; each jump pauses following. The session chooser jumps to
recorded session boundaries. It shows at most 64 entries in a scrollable popup,
with Earlier/More controls for longer runs. The list says when earlier history
is incomplete; configured session limits never create entries. The current
session follows the visible activity. **Go to call** (or Enter) goes to the
first indexed record of a run-wide call number. Earlier history loads forward
from the run's start, so until it has loaded the box shows no range and a call
not yet indexed says so; after that, a call that isn't recorded names the latest
recorded call. Without a connection it asks for a reconnect rather than waiting.
A session or jump-list pick replaces a call still being found. The jump list
lists compactions planned, applied, deferred or rejected, model errors, rejected
tool calls, failed, timed-out or nonzero-exit tool results and delayed archive
writes, latest first, so the last one leads. Each entry reads as controller
time, event and call, such as `0:08 · exec exited with status 1 · call 2`. It
pages by 64 with Later/Earlier controls and says when earlier history is still
loading. Jump to live cancels pending navigation, returns the reader to the
latest activity and resumes following. Reconnect restores a paused position by
its archived event sequence, independent of rebuilt row IDs.

At each session start, **Memory received** shows the exact recorded delivery,
including an explicitly available empty memento, no memento supplied, or unavailable
content. When both the controller observation and canonical start are present,
Readable shows the boundary once; Full retains both sources. A standalone canonical
start loads only its explicit delivery reference, never a previous workspace's
memento. Referenced observations remain inspectable even when their inline ordinal
or content is unavailable.

Published checkpoints show a stacked comparison of received memory and the
**Published memento**, plus a compact list of checkpoint files/images.
**Compare memory** and **Browse files** select that exact session in the existing
inspector. Background excerpt reads never change inspector selection. Submitted
mementos remain on their tool request; a request, successful tool result or controller
checkpoint intent does not create a published checkpoint. Reused memory remains
exactly as delivered, and an interrupted session gains no invented final capture.
File-change classification requires complete adjacent-checkpoint metadata and known
hashes; missing hashes or partial lists explicitly make classification unavailable.
Session controls describe the current memento harness, not a new harness contract.
Whole-run usage accounting is unchanged; this slice adds no per-session estimates.

The run header leads with progress against the run's frozen limits: the session,
the work turn within it, tokens charged of the token budget, controller time of
the wall-time limit, and what the run is doing, such as thinking, running a
command, handing off or saving a checkpoint. The limits come from the
`controller_started` observation. The transcript index updates this summary as
records arrive, apart from the payload working set, so eviction never changes
it. Until earlier history has loaded, a value appears only if live records make
it current. An ended run leads with its outcome, the sessions it completed and
the tokens charged, then cleanup. A session whose checkpoint the stop interrupted
isn't counted, and a failed cleanup names its first error. States, outcomes,
cleanup, evidence and accounting read as words with thousands separators, and
unavailable values stay distinct from zero.

A live run that has received no record for 30 seconds says so after its budget
line, measured from the record's arrival at the workbench rather than by any
clock in the archive, so a stalled worker and a stalled stream read the same
and neither is blamed. Once earlier history has loaded, the header adds a
context line: the latest work request's admitted estimate against the run's
context capacity with the estimate's basis, then, for a compaction harness,
the trigger and the compactions planned, applied, deferred and rejected. A
further line counts model errors and failed tool results when there are any.
While history loads these would be partial, so they stay absent. Each call's
status line adds its duration by the records' controller clock, the server's
prompt and generated counts and the generated tokens over the whole call once
its response or error is recorded; a count the server did not report is left
out, never shown as zero.

The run header and list name the orchestration reason, so an operator release
reads "released by operator". A run the daemon stopped monitoring shows its
`playtime runs release` command, and Cancel is off once the worker has stopped.
When the worker reported why its execution failed, the run details show that text
as a `Worker failure:` line.

A run opens on the inspector's **Results** tab, which totals what the index
has recorded once earlier history has loaded, and keeps totalling as live
records arrive: the time elapsed and the share of it in model requests by
purpose, with the rest as tools and controller; the calls by purpose with their
median and longest durations, the tokens the server reported and their rate
over the calls that reported them; calls settled with unknown usage, their
tokens charged and the time spent in them; calls the controller never
dispatched; model errors by recorded kind and the longest streak of parse
errors; tool calls by name, how many failed, exited non-zero or timed out, and
each distinct failure message with its count; compactions applied, planned,
deferred and rejected and when each was applied; a memento run's sessions
started and completed and handoffs the model skipped; and the latest
workspace's captured size, final once the run has ended. A line that counts
records is a link to the first of them. A call is counted when both its
request and its end are indexed, so a call still waiting reads as in progress
while the run goes on and as unsettled once it has ended, and a call dropped
at the open-call bound is counted as dropped. A memento request whose payload
is retained elsewhere keeps its handoff flag there, so such calls count on a
line of their own rather than as work; a rate or median is left out rather
than guessed. Under the totals, the final workspace's files are counted by
kind from the final capture listing, asked for once when an ended continuous
run opens, or from a memento run's last published checkpoint once the whole
checkpoint list is in hand (its latest checkpoint, named so, while the run
goes on), with its images shown as thumbnails and **Every file in Files**
for the rest; an ended run without a final capture says so rather than
listing an empty workspace. The thumbnails, at most 12, are asked for when
a listing arrives, and again, each time the tab draws, for any that a full
queue or a reconnect left pending; they are decoded one at a time in the
background from each image's verified bytes under the preview limits and
scaled to fit 224×168 pixels, and a newer request, another run or a new
connection stops the one in progress. A later listing keeps the thumbnails
of the content it lists again, under the new artifacts a memento run's next
checkpoint publishes, and drops the rest, so no more than one listing's are
held. One still loading, or without a preview, says so in its place. Each
thumbnail is a button, named **Open image** and the file's name, that opens
the image in place, with the name and size written under it, in cells of
one size. Reviewed views:
[continuous](../crates/playtime-ui/tests/snapshots/results.png),
[narrow](../crates/playtime-ui/tests/snapshots/results-narrow.png) and
[memento](../crates/playtime-ui/tests/snapshots/results-sessions.png); they
are synthetic scenes, not native execution evidence.
Memory compares delivered/published sources; publication does not verify model
claims. It shows 4 KiB excerpts of the delivered memory, the saved publication
and the controller evidence, whose source buttons page each whole text, and the
memory diff pages by 24 KiB. Files are saved versions, addressed only by opaque
content IDs. Downloads require an explicit destination and use the shared
verified, atomic download path.

At 1440×900 the three panes resize independently. At 900×600 the inspector becomes
a drawer and the run list can collapse. Escape closes enlargement/drawer; it never
cancels the experiment. Pending allowance/allocation and file change classification
are explicitly unavailable where the current API does not project them.

## Ownership and bounded work

- `model.rs` owns independent connection, selection, mutation and history states.
  Replies carry connection/selection/preview/inspection/launch generations and run IDs.
  Late replies cannot move selection, roll back lifecycle, or install old previews.
  A status notice about a run, such as its stream's end, a failed load or a
  cancellation, lasts only while that run is open. The launcher stops watching
  the run it left, and a reconnect there doesn't resume it. Other notices, such
  as a saved or failed download, stay until the next notice replaces them.
  Preview refreshes preserve pending and unresolved launches; their replies remain
  applicable after preview changes without moving a newer run selection. Run
  snapshots reject older `updated_at` values and preserve terminal/cancellation
  facts even at equal timestamps. A cancellation reply installs a fully prepared
  view so the status, summary and source agree; no lifecycle outcome is inferred.
- Inline boundary excerpts use at most two background reads, sharing the existing
  preview semaphore. Each memory source is verified through the shared client,
  limited to 256 KiB for preview, then excerpted to 2 KiB. At most 64 boundary
  views remain cached for the current window (under 512 KiB including metadata);
  offscreen results are discarded. Larger/exact sources remain available through
  the inspector. Publication sequence, connection, run and selection checks keep
  stale replies from replacing newer navigation or inspection.
- `backend.rs` owns one cancellable client runtime, one selected observer and at
  most two preview/decoder jobs. Private files, HTTP, JSON, hashes, comparisons and
  image decode stay outside egui callbacks. Closing the client cancels/joins its
  tasks, never the remote experiment. Only explicit Cancel emits cancellation.
  Initial attachment, fixed history pages, status polling and cold source reads
  retry transient failures with exponential backoff for at most 60 seconds per
  consecutive outage (including retry requests). Retries preserve the exact run
  and cursor. Successful reads reset their own budget; other failing reads keep
  the connection marked Reconnecting. Fatal errors require explicit Reconnect.
  Poll retries run separately so they do not stall history/live application.
- `transcript.rs` maintains the sequence index and payload working set. Live attach
  starts from the paired RunView anchor before independent earlier-history paging.
  Apply precedes acknowledgment. Repeated sequences must have identical content.
  Cold visible/source pages refetch independently while live ingestion continues.
  A final response replaces streamed text; unknown observations keep source data.
  Retained references resolve by matching published content metadata to opaque IDs,
  with an explicit bounded lookup and visible failure if not published/found.
  The index also keeps the jump list's entries and the latest call number, charged
  to the same 32 MiB bound, so the jump list and **Go to call** read no history.
- `progress.rs` keeps the run's progress from indexed records and words the run
  header. It holds the frozen limits, the count of completed sessions, the latest
  session's requests and the latest record's time and activity, so its memory
  stays bounded by one session. It also words each record's jump-list entry, if
  it has one.
- The run's results come from `playtime_client::report`, shared with the CLI's
  `runs report`: the index feeds it the same records it indexes, and the
  Results tab shows the sections it words. Calls pair their request and end
  by request identity in a bounded set of open calls, dropped in arrival
  order at the bound and counted as dropped; settled calls fold into
  per-purpose totals that keep the durations of the run's first 8,192 calls
  each for the median. Error kinds, tool names, distinct failure messages and
  compaction times are bounded too, with the overflow counted. Nothing in it
  reads model text as evidence. The number words both clients use (counts,
  sizes, durations, excerpts) are `playtime_client::words`.
- `ui.rs` renders prepared strings/pixels and emits intents. It virtualizes the
  timeline, caps expanded items and pages file metadata. No URL, file, HTML, SVG or
  script loader is installed. egui/eframe/egui_kittest are pinned to 0.34.3; image is
  pinned to 0.25.10 with only PNG/JPEG/WebP/GIF codecs.

| Resource | Enforced bound |
| --- | --- |
| Event inbox | 64 records and 4 MiB serialized bytes, backpressured |
| Transcript payload / index | 16 MiB / 32 MiB, conservative index accounting |
| Prepared timeline window / laid-out text per frame | 64 rows / 64 KiB, at most 40 KiB of it the inspector's |
| Inspector pages: source, file, read-mode text, run JSON, memory diff | 24 KiB per page |
| Prepared jump list | 64 entries per page; entries included in 32 MiB transcript bound |
| Prepared session chooser | 64 entries per page; session index included in 32 MiB transcript bound |
| Results totals | 4,096 open calls; 8,192 durations per purpose; 16 error kinds; 16 tool names; 24 failure messages; 64 compaction times; included in 32 MiB transcript bound. 1,024 settled calls remembered for late usage records, a constant outside that accounting |
| Inline boundary previews | 64 current-window entries; ≤512 KiB; 2 reads concurrently |
| Sparse timeline height cache | 2,048 measurements; ≤256 KiB |
| Apply work per frame | 100 prepared rows/replies or 4 ms, with deferred replies |
| Control queue / concurrent client tasks | 64 / 16 |
| Preview/decode jobs / live streams | 2 / 1 selected stream |
| Memory diff | 256 KiB and 4,000 lines per input; larger sources page separately |
| Static image | 4 MiB encoded, side ≤4096, ≤16 million pixels |
| GIF | 1024² canvas, 300 frames or 60 source seconds per explicit play |
| GIF pacing | incremental decode, UI acknowledgment, ≥34 ms between updates |
| Managed CPU pixels / GPU texture payload | 64 MiB / 64 MiB; one selected texture and at most 12 thumbnails of at most 224×168 pixels |

Missing memory remains unavailable, not an empty string or an unchanged diff.
Raw source has continuation controls. Image decoding checks dimensions before
allocation and configures decoder limits. GIFs start paused, never collect all
frames, and stop when deselected/hidden; replay is explicit. PNG/WebP animations
are labeled still previews. Transient decoder/download buffers are separate from
cache budgets, and `image` allocation limits are best effort, not an RSS guarantee.

Private layout/disclosure/identity-bound selection lives in `workbench.json` beside
shared client state, using the same protected-file policy. Launch/cancel intent and
a cursor alone are never restored. Reopening attaches from fresh paired anchors.

The 32 MiB index boundary stops observation visibly without acknowledging the
unapplied record. Segment navigation past that boundary is follow-up work; current
source refetch covers the indexed segment. The retained-payload inspector exposes
verified raw source; automatic rich reprojection of oversized referenced model
responses is also follow-up work. These limits are not hidden as successful
completion.

## Checks and fixtures

In addition to the [required workspace checks](development.md#required-checks-for-rust-changes):

```sh
cargo test --locked -p playtime-ui
./scripts/test-rust-ui-e2e.sh --backend fixture
```

The fixture process gate builds once, discovers actual Cargo executables, then
uses shared owned-process support with fresh roots, port zero, isolated client
state, readiness deadlines, 30-second cases and a 180-second suite. It launches
through CLI and inspects through the desktop backend, then tests UI lost-reply
recovery across closing/reopening. Assertions use public HTTP, never service
archive files. Failure bundles allowlist diagnostics and redact credentials.

The fixture gate isn't evidence about the real daemon; the service gate runs the
same desktop backend against it. Worker-loss recovery isn't planned (#58); see
[gate scope](development.md#gates-that-are-not-implemented).

`tests/support/generated.rs` produces 100,000 records across 100 sessions, over
10,000 activity rows and under 64 MiB serialized input. It includes Unicode,
unknown kinds, streamed-to-final replacement and a 980,000-byte single-line
payload. No generated archive is committed. The behavioral/media/HTTP/widget tests
cover stale replies, deduplication, cancellation uncertainty, missing memory,
explicit codecs, corrupt/oversized images, animation limits and real named controls.
The process fixtures supply actual disconnect/lost-reply behavior.

## Reviewed screenshots

Harness-capable services show the exact retained ID/version in the recipe editor,
with a single supported choice and inherited settings in a read-only disclosure.
Preview shows the effective saved settings. The run inspector's **Details** panel
shows **Archived harness** and the verified frozen configuration digest when that
identity was recorded. Loading an old archive never consults today's recipe head.
The [harness editor](../crates/playtime-ui/tests/snapshots/harness-editor.png),
[narrow editor](../crates/playtime-ui/tests/snapshots/harness-editor-narrow.png),
[preview](../crates/playtime-ui/tests/snapshots/harness-preview.png), and
[archive inspector](../crates/playtime-ui/tests/snapshots/harness-archive.png)
are synthetic presentation fixtures, not native execution evidence.

The separate `ui-snapshots` CI job pins Ubuntu 26.04 image digest
`sha256:c098726dd9b9733f3e885f8de0ef375206a311b0a317eadc40d347b1115fb944`,
Mesa `26.0.8-1ubuntu0.3`, LLVM `1:21.1.8-6ubuntu1`, and Vulkan loader
`1.4.341.0-1`. The selector requires the CPU Vulkan adapter with exact driver info
`Mesa 26.0.8-1ubuntu0.3 (LLVM 21.1.8)`; missing packages/renderer fail explicitly.
The job downloads the amd64 Mesa package from the [Ubuntu snapshot
service](https://snapshot.ubuntu.com/) for 2026-11-27 at 21:00 UTC.
It checks the SHA256 from the signed `resolute-updates/main` package
index before installation. The rest of the setup uses the usual mirrors.
Fonts come from the locked egui default-font package, with Hack behind the
proportional font. Viewport, scale 1, fake clock, and paused first animation
frame are fixed. No display server or inference GPU is required; ordinary
interaction tests do not create a renderer.

```sh
VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json cargo test --locked -p playtime-ui --features ui-snapshots --test snapshots
```

A missing/mismatched baseline writes `tests/snapshots/*.new.png`. Inspect each new
image and its diff before accepting it. After that review, the explicit update is:

```sh
UPDATE_SNAPSHOTS=1 VK_DRIVER_FILES=/usr/share/vulkan/icd.d/lvp_icd.json cargo test --locked -p playtime-ui --features ui-snapshots --test snapshots
```

Never update images just to make a check pass. Baselines cover launcher, readable
activity, memory/file image inspection, connection error/stale information,
900×600 layout, and the header of a running and an ended run. Their fixture labels
remain visible; screenshots are not evidence of real execution. The `trace-handoff`,
`trace-streaming` and `trace-long` pairs cover failed reads, an unpublished handoff,
provisional thinking and bounded long excerpts at both viewport sizes. Their
commands are synthetic data and never execute. The `session-memory` and
`session-interrupted` pairs show delivered/published memory with contextual file
controls, and a submitted handoff without a published checkpoint. These are
focused synthetic trace views, without the run-header fixture. The
[jump list](../crates/playtime-ui/tests/snapshots/jump-list.png) opens over a
synthetic continuous run with a model error, a failed command and compactions;
the [file text](../crates/playtime-ui/tests/snapshots/file-text.png) view shows the
first page of a synthetic CSV file, and
[read mode](../crates/playtime-ui/tests/snapshots/read-mode.png) the first page of a
synthetic long response.

The #124 projection was also inspected against retained native live archive
`20261023T054921Z-728c128b`: five calls, their associated commands/end-session
requests, the verification output `persistence-ok`, and exact source access. This
was read-only review of an existing run, not new inference or recovery evidence.

The #125 projection was additionally checked against retained Rust run
`20261023T052240Z-b3bdbbc6`: ten recorded sessions and ten published checkpoints,
including unchanged memory delivered again after a handoff. Navigation and source
rehydration agreed with reverse history, and checkpoint memento bytes matched their
archived digests. No archived commands or new inference were executed.

## Performance measurement

```sh
cargo run --release --locked -p playtime-ui --example ui-perf
```

This headless 60-second release measurement moves through prepared windows,
changes disclosure/selection and ingests 100 generated live records/second after
indexing the 100,000-record fixture. It reports frame quantiles, peak Linux RSS,
cache maxima and laid-out rows. Network/disk wait and initial generation are
excluded from frame timings. Hardware timing is deliberately outside ordinary CI.
See [the recorded measurement](rust-ui-performance.txt). This is prepared-view
performance evidence, not an end-to-end execution measurement. Service and
Docker/live gates exercise real run inspection separately; the complete
restart/recovery matrix remains unimplemented.

## Continuous compaction recipes

The harness selector now offers **Continuous conversation with compaction**.
Its editor exposes trigger percentage, retained complete exchanges, summary cap
and instructions. When the service advertises `allow_finish_run`, a checkbox
chooses whether the model can end the run with `finish_run`; clearing it notes
that the run lasts until its time or token limit, and the harness readback says
so. Memento handoff controls are inactive and hidden; shared model and budget
settings remain inherited. See the
[recipe workflow](rust-continuous-native.md#recipe-and-workbench-workflow).
The readable trace explains a stopped run: rejection reasons and details, a
response that reached its token limit, and the controller's stop reason and
diagnostics.

New reviewed synthetic screenshots:
[editor](../crates/playtime-ui/tests/snapshots/compaction-editor.png),
[narrow editor](../crates/playtime-ui/tests/snapshots/compaction-editor-narrow.png),
[trace](../crates/playtime-ui/tests/snapshots/compaction-trace.png).
These are presentation fixtures; native evidence comes from the separate saved
continuous API/workbench gate.

## Inference targets

With `inference_targets_v1`, the launcher and Models window show the configured
inference target picker. Switching machines clears cached inventory and preview,
invalidates outstanding replies through existing generations, and preserves recipe
edits. Background commands capture their target at submission. Already retained
launches and registration requests keep their original binding. Preview and run
details show the frozen target; see [target configuration](rust-inference-targets.md).
The target preview screenshots use synthetic metadata and the pinned renderer.

## Archived model details

Selecting a run loads its archived configuration through the existing verified
artifact download path, bounded to 4 MiB. This background read uses the exact
configuration reference in the run's confirmed harness projection. The timeline
and selected sidebar row show the locked model name. The Details inspector adds
model size, quantization, context, reasoning and sampling settings, Ollama version,
host and digest. Missing settings remain explicitly unrecorded. Recipe titles are
user-authored labels and may retain an earlier model's name; hovering shows the
full title. Model details never come from those titles or today's model inventory.
Selection and connection generations reject stale reads, and a newer read or a
reconnect cancels the one in flight, which frees its preview permit. Read
failures remain visible in Details; reconnecting retries them.

The `archived-model` wide/narrow snapshots use synthetic configuration. The ignored
`native_archived_model_readback` test can inspect an existing run using
`PLAYTIME_MODEL_CONNECTION`, `PLAYTIME_MODEL_RUN` and `PLAYTIME_MODEL_NAME`;
it starts no worker or inference.
