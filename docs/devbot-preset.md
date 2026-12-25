# Devbot Operator Advisor Preset (`--preset devbot`)

`playtime-chat --preset devbot` runs Playtime's compacting chat harness
(`ToolProfile::DevbotV1`, prompt `prompts/playtime-devbot-v1.txt`) as a
strictly read-and-preview-only operator advisor over a loopback
`devbot-service` instance.

## Authority boundaries

- Connects only to a literal loopback `http://127.0.0.1:<port>` address with
  `no_proxy` and redirects disabled, verifying `X-Devbot-Service-Instance` on
  every response.
- Reads its ephemeral project-scoped bearer token from an owner-only `0600`
  file (`--devbot-token-file`), never embedding the token, ephemeral port, or
  service instance in the session binding (`devbot-execution.json`), so saved
  conversations resume cleanly across `devbot-service` restarts.
- Exposes 10 read-only project inspection tools (`devbot_overview`,
  `devbot_goals`, `devbot_appraisals`, `devbot_findings`, `devbot_outcomes`,
  `devbot_inbox`, `devbot_mission`, `devbot_board`, `devbot_task_detail`,
  `devbot_read_file`) and 1 proposal tool (`devbot_propose_action`), which
  calls `POST /v1/previews` and returns a frozen `preview_id` for explicit
  operator confirmation. It has no shell, file-edit, signing, or action
  submission tool.

## CLI usage

Live service (typically launched by `devbot-service` with a held Strata
endpoint):

```sh
playtime-chat \
  --preset devbot \
  --endpoint http://127.0.0.1:<strata_port>/v1 \
  --model-lock /path/to/model.lock.json \
  --devbot-url http://127.0.0.1:<service_port> \
  --devbot-token-file /path/to/0600-chat-token \
  --devbot-instance <service_instance_hex> \
  --devbot-project <project_uuid> \
  --session /path/to/session-dir \
  --prompt "Summarize current goals and recent outcomes." \
  --json
```

Deterministic standalone simulator (for offline testing without a running
`devbot-service`):

```sh
playtime-chat \
  --preset devbot \
  --devbot-sim \
  --devbot-project 7d960776-ef99-49f6-9577-1f1d3478b890 \
  --endpoint http://127.0.0.1:<strata_port>/v1 \
  --model-lock /path/to/model.lock.json \
  --prompt "Inspect overview and propose approving the follow-up goal." \
  --json
```

## Verification

```sh
cargo test --locked -p playtime-engine --features test-harness
cargo test --locked -p playtime-harness
cargo test --locked -p playtime-chat
cargo clippy --locked -p playtime-engine -p playtime-harness -p playtime-chat --all-targets -- -D warnings
```
