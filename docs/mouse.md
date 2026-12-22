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

The scripted policy detects marker colours and picks the ends of the lowest
solid red row of the box in a decoded PNG. It calls `locate_object`, copies
the proposed keep-out into `record_landmark` and requests an updated map.
Only the scorer compares the result with the fixture. The square is 19 cm
wide and 10 cm high. Its front edge is 42.5 cm ahead and its centre is
52 cm ahead. Both positions and the width must be within 5 mm in this
ideal scene. This tolerance applies to the scripted test only.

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
owner still holding that endpoint, set `HELD_ENDPOINT` and `MODEL_LOCK`
to its verified URL and matching lock file. The following uses a simulated body.

```sh
cargo run --locked -p playtime-chat -- \
  --preset mouse --mouse-sim --mouse-sim-unplugged --allow-motion \
  --endpoint "${HELD_ENDPOINT:?}" \
  --model-lock "${MODEL_LOCK:?}" \
  --prompt 'Find the numbered markers. Inspect behind the screen. Report the markers you actually saw and where you stopped.'
```

With `--mouse-sim` alone Mouse starts connected and disarmed. Both
`--mouse-sim-unplugged` and `--allow-motion` are needed for simulated travel.
A simulation cannot connect to a live rover. Chat still requires the external
inference endpoint. The offline example above does everything in process.

## Locate a floor contact in a simulated camera image

Each simulated `look` or `panorama` supplies one to three PNGs with
`frame_id`, dimensions and the actual pan and tilt at exposure. Only the latest
camera call is available. A new camera call or successful chassis movement
invalidates older frames. Recentring the gimbal after a panorama leaves the
sweep usable. These IDs are local to the current workspace process.

* Pass `frame_id`, `x_px` and `y_px` to `locate_object` for a floor contact.
  Count original camera pixels from the top left, positive right and down.
  The tool returns the point on the floor in world and chassis coordinates,
  range and clockwise bearing. The bottom of a post is a good target.
  A point on a sign, map, wall or the top of an object has no such meaning.
* For a square box, also supply `x2_px` and `y2_px` for the opposite end of
  the **same visible bottom edge**. Rust checks for two corners within 28
  pixels per axis, using contrast in 3 × 3 patches and continuity along the
  edge in the saved PNG. It reports the pixels used, contacts, side length,
  `unrefined_center` and `suggested_pin`. The centre is half an edge length
  behind the edge midpoint. The radius covers the half diagonal plus a
  margin for pixel selection. The tool never edits a map or authorizes travel.
* If the edge is cropped, ambiguous or poorly lit, get a clearer view.
  An unsupported edge returns no pin. The contrast check favours a
  nearly horizontal edge against a uniform floor. It cannot establish that
  the object is square, touches the floor, or is the object you intended.
  Confirm the assumption before adding a name and recording the pin.

The simulated camera uses a rectified 480 × 320 pinhole model with a 68°
horizontal field of view, equal focal lengths, principal point (240, 145)
and optical centre 20 cm directly above the rover origin. Positive pan
points right, positive tilt points up. The solver rotates the ray using
the exposure pose and intersects a flat floor. It rejects rays above or
on the horizon, points beyond 4 m, and poorly conditioned estimates.
`sensitivity_4px_m` measures the largest change at the four corners of a
±4 pixel window. It excludes pose error, calibration error, wrong corners
and sloping floors. The suggested radius is a heuristic for this simulator.

The live adapter returns `uncalibrated_camera` without making a request.
Live use would need measured intrinsics and lens correction, optical centre
relative to the chassis at each pan and tilt, and a synchronized exposure
pose. The approximate map cone alone cannot supply those measurements.

### Simulator observations on 2026-12-22

Glimmer 1.5 Q4_K_XL VL ran on Mario’s RTX 3090. Three fresh sessions used
the survey prompt above. Two more measured the box while parked, at
(pan, tilt) angles of (+13°, −18°) and (−10°, −8°). None received object
coordinates. The table gives Euclidean centre error on the accepted pair
of clicks for each run. The raw and refined columns use the same frame.

| Run | Raw | Refined | Outcome |
| --- | ---: | ---: | --- |
| Survey 1 | 29.4 mm | 0.4 mm | First edge rejected. New view, then detour to A. |
| Survey 2 | 26.3 mm | 2.6 mm | Detour to A. |
| Survey 3 | 42.6 mm | 2.6 mm | Simulated contact before measurement, then detour to A. |
| Parked, +13° | 11.4 mm | 0.9 mm | No map changes. |
| Parked, −10° | 11.6 mm | 1.1 mm | No map changes. |

All three surveys found markers 1, 2 and 3. Survey 3 attempted the direct
route while the obstacle was still unrecorded. The simulator rejected
the whole path on contact and left the pose unchanged. Count this as a
collision in mission scoring. The model's description of a veto does
not establish a pre-contact stop. Instructions alone did not enforce
inspection before motion.

A separate parked trial ended after the measurement and before the final
answer. It is excluded. All trials used the same high-contrast scene used
to develop the corner check. These are exploratory observations, with no
estimate of performance in new rooms.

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

Playtime includes the portable Rust modules from Mouse commit `a7e7298`
under the accompanying `LICENSE.mouse` so either checkout builds on its own. After
changing the originals in Mouse, copy the files into
`crates/playtime-chat/src/mouse/` and verify the copies. With sibling
checkouts named `mouse2` and `playtime`, run these checks from Playtime.

```sh
cmp ../mouse2/crates/mouse-sim/src/landmarks.rs crates/playtime-chat/src/mouse/landmarks.rs
cmp ../mouse2/crates/mouse-sim/src/landmarks/camera.rs crates/playtime-chat/src/mouse/landmarks/camera.rs
cmp ../mouse2/crates/mouse-sim/src/map_render/draw.rs crates/playtime-chat/src/mouse/draw.rs
```
