# Playtime Operator Chat UI (`playtime-chat-ui`)

`playtime-chat-ui` provides a reusable `egui` Operator Chat widget
(`ChatPanel` + `ChatBackend`) and a standalone desktop binary for driving
`playtime-chat --json` across every preset (`mouse`, `workshop`, `coding-host`,
`devbot`).

## Features

- **Reusable library (`playtime_chat_ui`):**
  - `ChatPanel`: docked/embeddable `egui` chat view with session switcher,
    model/profile pill, context-window occupancy + compaction warning pill,
    Shift+Enter / Ctrl+Enter composer, live tool timeline with expandable JSON
    details, collapsible thinking, lightweight Markdown rendering, inline image
    thumbnails (click to enlarge), checkpoint recovery banner, and `Confirm & Run`
    action preview cards.
  - `ChatBackend`: pluggable trait implemented by `PlaytimeRunner` (and ready
    for HTTP service clients such as Devbot Desktop or host embedders such as
    Mouse Desktop).
- **Mouse safety model (`--preset mouse`):**
  - Defaults to **Read-only** mode (`--allow-motion` omitted). When the model
    invokes a bounded move (`step`, `drive_around`) and `playtime-chat` returns
    `motion_disabled`, the UI renders an inline **Confirm & Run** card showing
    the exact parameters and target `moused` endpoint (`POST /step` or
    `POST /roam`).
  - Flipping the header **Read-only / Motion armed** toggle starts a fresh
    session bound to the selected authority mode (`playtime-harness` pins
    `allow_motion` into each session's configuration digest).
  - A coral **STOP Rover** button in the header immediately dispatches
    `POST /stop` when a live `--mouse-url` is configured.
  - Successful `look` calls against a live `--mouse-url` attach the captured
    JPEG frame inline inside the turn card.

## Running standalone

### 1. Live Mouse via a managed Playtime profile hold

```sh
cargo run --locked --release -p playtime-chat-ui -- \
  --preset mouse \
  --profile mario-glimmer15-q4xl-vl-3090 \
  --mouse-url http://mouse.local:7421
```

This acquires the profile through `run-strata.py <profile> --hold`, streams
live turns through `playtime-chat --json`, and releases the hold cleanly on
window close.

### 2. Simulated Mouse or an already-held endpoint

```sh
cargo run --locked --release -p playtime-chat-ui -- \
  --preset mouse --mouse-sim \
  --endpoint http://127.0.0.1:8092/v1 \
  --model-lock models/mario-llama-glimmer15-q4xl-vl-3090-v1.lock.json
```

### 3. Offline UI preview (no model server)

```sh
cargo run --locked --release -p playtime-chat-ui -- --preset mouse --demo
```

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --locked -p playtime-chat-ui
cargo test --workspace --locked
python3 -m unittest discover -s tests -v
```
