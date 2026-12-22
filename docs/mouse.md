# Mouse spatial tools

## Reproduce the offline mission

Run this from the Playtime checkout with the locked Rust dependencies cached.

```sh
cargo run --locked --offline -p playtime-chat --example mouse_missions -- \
  --mouse-sim --out runs/mouse-spatial
```

The example has no live target or model option. It creates a fresh simulated
room and exercises the same Mouse tools as chat. Open
`runs/mouse-spatial/replay.html` in a browser to compare the survey, detour
and arrival. The replay embeds every image and the tool trace, so
it also works as a standalone file. The command additionally writes
`report.json`, three rover-up PNG maps and two three-view camera sweeps.
It overwrites these names on rerun. Omit `--out` for a pass/fail run with no files.

| Evidence | What to check |
| --- | --- |
| `map-initial.png` and `before-0.png` through `before-2.png` | The screen hides marker 3. Markers 1 and 2 flank a red box. The direct LiDAR route to A crosses the box. |
| `map-keepout.png` | The red pin excludes the box. The blue path to A bends right. |
| `map-arrived.png` and `after-0.png` through `after-2.png` | Marker 3 comes into view. The map rotates with Mouse and retains the pin and trail. |
| `report.json` | Compare the unpinned control with the pinned run, then inspect each tool call, outcome and image filename. |

The script detects marker and box colours in decoded PNGs. It supplies the
fixture's measured box position (0.52 m ahead) and a conservative 0.10 m radius.
It is a regression test of the observation, memory and motion interfaces.
It does not evaluate a model's ability to recognize objects or estimate depth.

The simulated scanner is 58 mm ahead of the chassis centre, with the same
rear mask as `Mount::mouse()`. Only the camera and the contact check see
the low box until a pin is recorded. A simulated contact rejects the entire
path before updating the pose. The simulator uses three fixed inspection
stations and straight segments with optional detours around one pin. Its
instant moves omit inertia, wheel slip, steering transients and localization
error. The Pi computes its own frontier candidates and blends real paths.

Run the mission and the loopback API tests with
`cargo test --locked --offline -p playtime-chat`. The HTTP fixture uses a
private ephemeral loopback port.

## Try the mission in chat

For a separate model experiment, first hold and verify the Mario vision
endpoint as described in [the console guide](rust-chat-console.md). With the
owner still holding that endpoint, the following uses a simulated body.

```sh
cargo run --locked -p playtime-chat -- \
  --preset mouse --mouse-sim --mouse-sim-unplugged --allow-motion \
  --endpoint http://127.0.0.1:18083 \
  --model-lock models/mario-llama-glimmer15-q4xl-vl-v1.lock.json \
  --prompt 'Find the numbered markers. Inspect behind the screen. If you see the red box, its measured centre is 0.52 m straight ahead of your starting pose and its radius is 0.10 m. Record it as a low obstacle before moving. Report the markers you actually saw and where you stopped.'
```

With `--mouse-sim` alone Mouse starts connected and disarmed. Both
`--mouse-sim-unplugged` and `--allow-motion` are needed for simulated travel.
A simulation cannot connect to a live rover. Chat still requires the external
inference endpoint. The offline example above does everything in process.

## What the model receives

`get_map_image` returns one PNG and a compact JSON snapshot.

| Field | Contents |
| --- | --- |
| `body` | Sensor readings, inferred charging state, independent tether state, gimbal and motion gate |
| `space` | Revision, rover pose, camera pan, approximate 68° horizontal field of view, routes, landmarks, trail length and sector triples of bearing, minimum range and masked flag |
| `experience` | Up to eight recent action outcomes including vetoes, stop reasons and settling status |
| `purpose` | The current user request, capped at 1,024 characters |

World +X is right and +Y forward at zero heading. Positive pivot, yaw and pan
turn clockwise to the right. The PNG always shows chassis forward at the top.
The amber cone shows viewing direction and approximate width, independent
of visibility behind walls. Red numbered pins mark keep-outs. The image
legend names the first six pins. JSON includes the first 24 and a count of
any others. Every pin participates in path checks.

* `record_landmark` takes a name, radius (0.04–0.50 m), explicit
  `low_obstacle` flag and one complete pair of coordinates. Use world
  `x_m/y_m`, chassis `dx_m/dy_m`, or chassis `bearing_deg/range_m`.
  A visual keep-out survives free LiDAR returns. Refresh the map after a pin.
* `navigate_to_viewpoint` takes an ID and revision from the latest image.
  The adapter checks for a matching target and current feasible route again.
  A stationary map refresh may advance the revision. The original ID must
  still refer to the same location and heading. A stale response requires a
  new map. A position goal does not request a separate final heading pivot.
* `move_path` accepts 1–12 waypoints relative to the same starting frame,
  with +dx forward and +dy right. Segments must be at least 5 cm, each point
  within 1.2 m of the start, and total travel at most 2.4 m.
* `step` accepts 5–25 cm forward or pivots of 5–90° either way. All wheel
  requests require an idle supervisor, explicit motion permission and a
  confirmed disconnected tether. Charging and full estimates veto motion.
  Check both `ok` and `settled` before claiming arrival.
* `look` and `panorama` prefer the Pi's `estimated_settle_ms`, falling back
  to the sum of absolute axis travel. After settling, the adapter discards
  the first cached JPEG. Where a frame sequence is available, it requires a
  newer frame. On older servers without sequence numbers freshness is
  best effort.

The simulator state, recent outcomes and offered viewpoints live in the
current process. Opening a new process resets them, even for a resumed
conversation. Persistent free-form observations belong in `update_notes`.
On the Pi, the daemon owns landmark storage and the final collision veto.

## Live API and renderer maintenance

The live adapter reads `/status`, `/motion`, `/snapshot.jpg`, `/map?cells=1`,
`/viewpoints` and `/lidar/sectors`. It posts to `/gimbal`, `/landmarks`,
`/step`, `/path` and `/stop`. Path acceptance starts polling for the
matching completed step. Ambiguous dispatch errors trigger bounded stop
cleanup. There is no automatic move retry or model tool for changing
tether or arming state.

The standalone Mouse advisor can pair a frozen
`mouse_sim::map_render::snapshot` with
`mouse_vlm::client::request_advice_with_map`. Use the same pose, revision
and ordered candidate slice in both. If the application uses a scan counter,
stamp the map with that counter at capture time. Existing camera-only
callers continue to use `request_advice`.

Playtime includes the two portable Rust modules from Mouse commit `1a95137`
under the accompanying `LICENSE.mouse` so either checkout builds on its own. After
changing the originals in Mouse, copy both files into
`crates/playtime-chat/src/mouse/` and verify the copies. With sibling
checkouts named `mouse2` and `playtime`, run these checks from Playtime.

```sh
cmp ../mouse2/crates/mouse-sim/src/landmarks.rs crates/playtime-chat/src/mouse/landmarks.rs
cmp ../mouse2/crates/mouse-sim/src/map_render/draw.rs crates/playtime-chat/src/mouse/draw.rs
```
