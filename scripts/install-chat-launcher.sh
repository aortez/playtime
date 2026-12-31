#!/usr/bin/env bash
# Install a self-contained chat launcher outside project tool roots. With
# --hold-only, install only what a daemon's Strata holds use: the wrapper,
# verifier, presets and reviewed locks, without building the chat binaries.
# With --bins-only, build and atomically install only playtime-chat and
# playtime-task, preserving existing presets.json, model locks and helper
# scripts in the destination directory.
# With --static-task, playtime-task is a static musl build, which also runs
# inside a project's container (may be combined with --bins-only).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
hold_only=0
bins_only=0
static_task=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --hold-only) hold_only=1 ;;
    --bins-only) bins_only=1 ;;
    --static-task) static_task=1 ;;
    *)
      echo 'usage: scripts/install-chat-launcher.sh [--hold-only | [--bins-only] [--static-task]]' >&2
      exit 2
      ;;
  esac
  shift
done
if (( hold_only && (bins_only || static_task) )); then
  echo 'usage: scripts/install-chat-launcher.sh [--hold-only | [--bins-only] [--static-task]]' >&2
  exit 2
fi
destination="${PLAYTIME_CHAT_INSTALL_DIR:-$HOME/.local/lib/playtime-chat}"
case "$destination" in
  /*) ;;
  *) echo 'PLAYTIME_CHAT_INSTALL_DIR must be absolute' >&2; exit 1 ;;
esac
if (( ! hold_only )); then
  cargo build --release --locked -p playtime-chat
fi
task=target/release/playtime-task
if (( static_task )); then
  # The musl target links statically by default. Check the result anyway.
  cargo build --release --locked --target x86_64-unknown-linux-musl -p playtime-chat --bin playtime-task
  task=target/x86_64-unknown-linux-musl/release/playtime-task
  python3 -I - "$task" <<'EOF'
import struct
import sys

# A static ELF64 file has no program interpreter and needs no shared library.
data = open(sys.argv[1], "rb").read()
if data[:6] != b"\x7fELF\x02\x01":
    sys.exit("playtime-task is not a little-endian ELF64 file")
(table,) = struct.unpack_from("<Q", data, 0x20)
size, count = struct.unpack_from("<HH", data, 0x36)
for header in range(table, table + size * count, size):
    (kind,) = struct.unpack_from("<I", data, header)
    if kind == 3:  # PT_INTERP
        sys.exit("playtime-task is not static: it names a program interpreter")
    if kind == 2:  # PT_DYNAMIC
        (start,) = struct.unpack_from("<Q", data, header + 8)
        (length,) = struct.unpack_from("<Q", data, header + 32)
        for entry in range(start, start + length, 16):
            (tag,) = struct.unpack_from("<q", data, entry)
            if tag == 0:  # DT_NULL
                break
            if tag == 1:  # DT_NEEDED
                sys.exit("playtime-task is not static: it needs a shared library")
EOF
fi
install -d -m 700 "$destination"
if (( ! hold_only )); then
  install -m 755 target/release/playtime-chat "$destination/.playtime-chat.tmp.$$"
  mv -f "$destination/.playtime-chat.tmp.$$" "$destination/playtime-chat"
  install -m 755 target/release/playtime-stage-supervisor "$destination/.playtime-stage-supervisor.tmp.$$"
  mv -f "$destination/.playtime-stage-supervisor.tmp.$$" "$destination/playtime-stage-supervisor"
  install -m 755 "$task" "$destination/.playtime-task.tmp.$$"
  mv -f "$destination/.playtime-task.tmp.$$" "$destination/playtime-task"
fi
if (( ! bins_only )); then
  install -m 755 scripts/chat/run-strata.py scripts/chat/verify-strata-host.py scripts/chat/project_environment.py \
      scripts/chat/llama-session.py "$destination/"
  install -m 644 scripts/chat/launch_protocol.py "$destination/"
  install -m 600 scripts/chat/presets.json models/framework-strata-gyro-m-fast-v2.lock.json \
      models/framework-strata-gyro-m-fast-v3.lock.json \
      models/mario-strata-gyro-m-fast-v1.lock.json \
      models/mario-strata-qwen4-ultra-v1.lock.json \
      models/mario-strata-unsloth-iq4-v1.lock.json \
      models/mario-llama-glimmer15-q4xl-v1.lock.json \
      models/mario-llama-glimmer15-q4xl-v2.lock.json \
      models/mario-llama-glimmer15-q4xl-vl-v1.lock.json \
      models/mario-llama-glimmer15-q4xl-vl-v2.lock.json \
      models/mario-llama-glimmer15-q4xl-vl-3090-v1.lock.json \
      models/mario-llama-glimmer15-q4xl-vl-3090-v2.lock.json \
      models/bird-strata-gyro-m-fast-v2.lock.json models/bird-basalt-iq4-v1.lock.json \
      models/bird-basalt-iq4-v2.lock.json models/bird-basalt-nvfp4-v1.lock.json \
      models/bird-basalt-nvfp4-v2.lock.json models/bird-basalt-q5-256k-v1.lock.json \
      models/bird-basalt-q5-256k-v2.lock.json models/bird-basalt-deepseek-1214-v1.lock.json \
      models/bird-basalt-mistral5-nano-v1.lock.json \
      models/bird-basalt-mistral5-nano-v2.lock.json \
      models/bird-basalt-mistral5-nano-v3.lock.json \
      models/bird-basalt-mistral5-nano-v4.lock.json \
      models/bird-basalt-glimmer15-v1.lock.json \
      models/bird-basalt-glimmer15-v2.lock.json \
      models/bird-basalt-glimmer15-v3.lock.json \
      models/local-llama-lfm2.5-350m-v1.lock.json \
      models/local-llama-qwen3-1.7b-v1.lock.json models/local-llama-qwen3.5-0.8b-v1.lock.json \
      environments/general.lock.json "$destination/"
  install -m 600 workshop/tool.py "$destination/tool.py"
fi
if (( hold_only )); then
  printf 'Installed the Playtime launcher for Strata holds in %s\n' "$destination"
elif (( bins_only )); then
  printf 'Installed Playtime binaries (preserving presets and locks) in %s\n' "$destination"
else
  printf 'Installed Playtime chat in %s\n' "$destination"
  printf 'Add the [[harness]] entry from docs/rust-chat-launcher.md to codex-launcher.toml.\n'
fi
