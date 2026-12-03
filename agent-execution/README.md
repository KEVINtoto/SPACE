# Agent execution for SPACE

This Cargo workspace implements phases 1 through 6 of the
[implementation plan](../implementation_plan.md). It uses Rust 1.100.0 and
builds independently of the SPACE server workspace.

| Crate | Responsibility |
| --- | --- |
| `agent-sandbox-protocol` | Typed tool inputs, result envelopes, artifacts and lifecycle states |
| `agent-tool-gateway` | SQLite workspaces, artifact storage, audit, and `run_code`, `run_browser`, and `run_computer` over HTTP and MCP |
| `agent-space-client` | Native v1 sandbox, operation, command, process, file and port APIs |
| `agent-mock-space` | HTTP and SSE simulator with local process and Docker execution backends |
| `agent-browserd` | Linux guest Chromium service with a Rust CDP client and a versioned egress proxy |
| `agent-computerd` | Linux guest screenshots, XTest input, clipboard and frame fencing |
| `agent-guest-ctl` | Guest CLI for the local command bridge |

## Build and verify

Run the first block from `agent-execution/`.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo run -p agent-tool-gateway --bin export-schemas --locked -- --check
```

Run `cargo run -p agent-tool-gateway --bin export-schemas --locked` to regenerate
the four files in `schemas/`. The contract tests bind ephemeral loopback ports
and check the wire format against SPACE's M1 OpenAPI baseline and its
network-policy fixture. Run `cargo arch` from the SPACE repository root.

To test with an installed Chromium executable, run the browser integration
fixture with a temporary browser profile and a local HTTP test page.

```sh
AGENT_TEST_CHROMIUM=/path/to/chromium \
  cargo test -p agent-browserd --lib --locked -- --ignored
```

## Run the gateway

Set `SPACE_API_URL`, `SPACE_DATA_PLANE_URL`, and `SPACE_API_TOKEN` for the
SPACE Native API. To use the combined local simulator, set both URLs to
`http://127.0.0.1:8080`.

For these examples, set `GATEWAY_API_TOKENS` to the same single token in the
Gateway and client shells.

```sh
cargo run -p agent-tool-gateway --locked
curl -sS http://127.0.0.1:8787/v1/tools/call \
  -H "Authorization: Bearer ${GATEWAY_API_TOKENS}" \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: example-call' \
  -d '{"tool":"run_code","input":{"session_id":"example-session","language":"python","code":"print(42)"}}'
```

The same `session_id` binds subsequent calls to the same workspace. The
gateway stages code under `/home/user/workspace/.agent-run/`, runs the selected
interpreter, and removes the script after execution. Relative input and output
paths resolve against `cwd`. Artifact imports resolve under the workspace's
`artifacts/` directory. Artifact downloads use `GET /v1/artifacts/{artifact_id}`.

| Endpoint | Purpose |
| --- | --- |
| `GET /healthz`, `GET /readyz` | Liveness and SQLite readiness |
| `GET /v1/tools/schemas` | Input schemas for all three tools and the shared result schema |
| `POST /v1/tools/calls/{call_id}:cancel` | Request cancellation of an active call |
| `POST /v1/workspaces`, `GET /v1/workspaces/{id}` | Create or inspect the workspace and its sandbox roles |
| `POST /v1/workspaces/{id}:pause`, `:suspend`, `:wake` | Change workspace lifecycle |
| `DELETE /v1/workspaces/{id}` | Drain tool calls and delete the workspace's sandboxes |
| `/mcp` | MCP Streamable HTTP |

Every business endpoint uses a configured Gateway bearer token. MCP HTTP
clients also send an exact allowed `Origin`. The default is
`http://127.0.0.1:8787`. Set `GATEWAY_MCP_ORIGINS` to a comma-separated list
of origins for your clients. Use `GATEWAY_BEHIND_TLS_PROXY=true` and explicit
HTTPS origins for a non-loopback listener behind a TLS reverse proxy.

For a trusted local MCP client, use the stdio transport.

```sh
cargo run -p agent-tool-gateway --locked -- --mcp-stdio
```

| Setting | Default or effect |
| --- | --- |
| `GATEWAY_LISTEN` | `127.0.0.1:8787` |
| `GATEWAY_DATA_DIR` | `.agent-gateway`, with one gateway process per directory |
| `SPACE_TEMPLATE` | `code-runtime:latest` |
| `GATEWAY_WORKSPACE_TOPOLOGY` | `unified`. Select `isolated_by_tool` for code and UI roles |
| `SPACE_CODE_TEMPLATE`, `SPACE_UI_TEMPLATE` | Optional template overrides for isolated roles |
| `GATEWAY_NETWORK_POLICY`, `GATEWAY_UI_NETWORK_POLICY` | Native V1 policy JSON with default-deny egress. The UI override applies to the browser proxy and to the Native policy of a separate UI sandbox |
| `GATEWAY_GUEST_TRANSPORT` | `auto` prefers port sessions and selects the command bridge during preflight if the port route is unavailable. Also accepts `port_session_only` and `command_bridge_only` |
| `GATEWAY_UI_BUSY_POLICY` | `wait` queues calls for the same desktop. `reject` returns `IN_FLIGHT` |
| `GATEWAY_MAX_WORKSPACES`, `GATEWAY_MAX_PARALLEL_CALLS` | 16 workspaces and 8 concurrent calls |
| `GATEWAY_MAX_OUTPUT_BYTES`, `GATEWAY_MAX_ARTIFACT_BYTES` | 1 MiB combined output and 32 MiB per import or collection |
| `GATEWAY_MAX_FRAME_BYTES` | 4 MiB per PNG screenshot |
| `GATEWAY_PROCESS_MEMORY_MIB`, `GATEWAY_PROCESS_TASKS` | Linux address-space and process soft isolation via `prlimit`, with defaults of 8192 MiB and 256 tasks |
| `GATEWAY_SAMPLE_SANDBOX_STATS` | `false`. Enables a separate sandbox observation in `usage` |
| `GATEWAY_AUTO_IDLE_LIFECYCLE_ENABLED` | `false`. When enabled, inherit the configured SPACE lifecycle policy |
| `GATEWAY_REPLAY_KEY`, `GATEWAY_REPLAY_TTL_SECONDS` | Optional base64-encoded 32-byte AES-GCM key and TTL in seconds, default 3600 |

The timeout starts after workspace readiness and covers staging and guest
execution. The gateway first sends SIGTERM and then SIGKILL if the process
remains live after the grace period. A longer Native command timeout bounds
execution after a gateway crash. Linux execution raises
`oom_score_adj` to 500 and applies both the hard and soft process limits.
The Darwin local simulator exercises protocol and state behavior.

SQLite retains the request fingerprint and allowlisted result metadata.
A repeated call with the same ID and different input returns
`IDEMPOTENCY_CONFLICT`. A dispatched request whose outcome cannot be established
returns `OUTCOME_UNKNOWN`. With the default replay settings, repeated calls
return redacted results. Expiry removes the optional encrypted payload while
retaining the idempotency record.

## Run browser actions

Use a guest template containing headed Chromium, `agent-browserd` and
`/usr/local/bin/agent-guest-ctl`. Set `SPACE_TEMPLATE` for unified workspaces
or `SPACE_UI_TEMPLATE` for the UI role in isolated workspaces. A workspace
already bound to a code-only template needs a new session ID to use a browser
template.

```sh
curl -sS http://127.0.0.1:8787/v1/tools/call \
  -H "Authorization: Bearer ${GATEWAY_API_TOKENS}" \
  -H 'Content-Type: application/json' \
  -d '{"tool":"run_browser","input":{"session_id":"browser-example","action":"snapshot"}}'
```

The first action creates a default isolated Chromium context for the session.
Use `create_context` for another isolated context and `new_tab` for another
tab in an existing context. Pass the returned `context_id` and `page_id` to
select a tab explicitly. Live results carry action-specific content under
`result.data`. Screenshots and downloads use the existing artifact endpoint.
Imports are written into a protected, call-specific directory under
`/var/lib/agentbrowser/uploads`. The live result reports their guest paths in
`result.uploads`. Redacted replay carries context and tab IDs, URL origin
and artifact references. The same tool and schema are available over MCP.

The Gateway checks guest health, provisions a guest token and verifies the
egress policy version before dispatch. After a write may have been sent, loss
of its result returns `OUTCOME_UNKNOWN` without redispatch. The UI gate
requires a terminal receipt from the original daemon boot or confirmation of
a replacement boot before it admits another action. Chromium context IDs
survive a daemon restart while Chromium stays up. IDs lost on Chromium
restart return `SESSION_EXPIRED`. Storage-state export covers cookies and
localStorage for observed HTTP(S) origins. The daemon stores the origin
index under its private runtime directory so it can export those origins
after a daemon restart. SQLite keeps the pending action marker and the
original call's idempotency record across Gateway restarts.

The Linux guest must supply the initialization stamp `/run/agent-init/ready`,
agent accounts and permissions, protected spool and artifact directories, and
Chromium's loopback CDP listener owned by `agentbrowser`. Run the daemon with
the guest `agentui` account. Its default control listen address is
`0.0.0.0:891`. For bridge-only guests, bind it to `127.0.0.1:891`. The browser
proxy listens on `127.0.0.1:893`. Chromium must use that proxy, with guest
firewall rules enforcing the egress path and managed Chromium policy blocking
local URL schemes. The download root needs write and traversal access for
both guest services through a dedicated shared group. Keep `agentbrowser` out
of `agentui`'s private token and spool group. The Firecracker recipe and Docker fixture share the desktop accounts, firewall,
and Chromium managed policy.

For rollback, stop the phase 4 Gateway and start the phase 3 binary with the
same data directory. The optional browser migration has its own SQLx history.
Phase 3 continues to serve `run_code` using the base history. When moving
forward to phase 4 again, the Gateway reconciles pending browser actions
before admitting additional UI work.

## Run computer actions

Use the desktop guest from the browser section with `agent-computerd` running
as `agentui` alongside `agent-browserd`. The computer service listens on
`0.0.0.0:892`, or on `127.0.0.1:892` with `--bind` for bridge-only
deployments. It requires the initialization stamp, XTEST, and the
`agentbrowser`-owned Xauthority for the local display `:99`. The Guest
token and desktop lock are shared with the browser service.

```sh
curl -sS http://127.0.0.1:8787/v1/tools/call \
  -H "Authorization: Bearer ${GATEWAY_API_TOKENS}" \
  -H 'Content-Type: application/json' \
  -d '{"tool":"run_computer","input":{"session_id":"browser-example","action":"observe"}}'
```

Pass `result.frame_id` as `expected_frame_id` on input actions. Smart
fencing checks the active window, the target area for pointer actions, and
overall screen changes. Strict fencing also requires the captured pixels to
match exactly. A `STALE_FRAME` result includes `error.details.reason` and
`current_frame_id`. Observe again before retrying input. Use
`frame_fence: "none"` for intentional input without a screenshot baseline.

PNG screenshots are available through `result.frames[].artifact_id`.
Capture defaults to `post_action_settled`. Use `keyframes` for samples
during and after an action, `before_and_after` for a pixel difference and its
bounding box, or `none` to skip automatic capture. The minimum keyframe
interval is 100 ms. Clipboard contents and window titles are omitted from
default redacted replay. Use `clipboard_read` with `capture: "none"` to
retrieve text alone.

The phase 5 Gateway uses the existing database schema and reads phase 4
browser receipts. Before rolling back to phase 4, drain the Gateway and resolve
any pending computer action using phase 5. If a computer marker remains, phase 4
blocks browser calls for that workspace until phase 5 confirms guest cleanup.
Phase 4 can still serve code calls and browser calls for other workspaces.

To exercise the X11 backend, supply a disposable Xvfb display with XTEST and
its authority file. The display is used for input injection and clipboard tests.

```sh
AGENT_TEST_X11_DISPLAY=:130 AGENT_TEST_X11_AUTHORITY=/path/to/Xauthority \
  cargo test -p agent-computerd --lib --locked xvfb_fences_input_and_serves_clipboard_and_cancel_receipts -- --ignored
```

## Build and publish the agent desktop template

Build the three binaries for the Linux guest architecture. From
`agent-execution/`, package the binaries and shared guest setup files into
a deterministic TAR:

```sh
cargo build --release --locked -p agent-browserd -p agent-computerd -p agent-guest-ctl
cargo run --locked -p agent-tool-gateway --bin publish_template -- \
  pack --bin-dir target/release --output /tmp/agent-sandbox.tar
```

An authorized builder operator uploads the TAR through build-manager
`UploadBlob` using the deployment's internal TLS identity. Use the returned
SHA-256 as `AGENT_SANDBOX_BLOB_SHA256`. Set `AGENT_BROWSER_CONTENT_HASH` to
the parent release's immutable `sha256:…` or `blake3:…` digest.

```sh
cargo run --locked -p agent-tool-gateway --bin publish_template -- submit \
  --base "agent-browser@${AGENT_BROWSER_CONTENT_HASH}" \
  --blob-sha256 "${AGENT_SANDBOX_BLOB_SHA256}" --dry-run
```

On an authorized deployment, set `SPACE_API_URL` and `SPACE_API_TOKEN`
for the Admin API and run the same command without `--dry-run`. It submits
one build and polls the job. It prints an immutable `agent-sandbox@…`
reference on success. Use `status --job-id <id>` to check an existing job.
Pass `--publish-tag latest` only when intentionally promoting that tag.
Set the Gateway's `SPACE_TEMPLATE` or `SPACE_UI_TEMPLATE` to the returned
reference.

The [Firecracker recipe](../templates/firecracker/recipes/agent-sandbox.toml)
requires a builder and worker release that supports schema-2 template apps.
The template mounts a bounded `/tmp` tmpfs and initializes Xauthority and the
guest firewall before `spaced` or a desktop service starts. Switch the Gateway's
template reference back to the previous digest to roll back the selection for new
workspaces. Existing sandboxes retain their resolved template.

## Test the desktop in Docker

Run the image build from the SPACE repository root:

```sh
docker build -t space-agent-sandbox-dev \
  -f agent-execution/docker/agent-sandbox-dev/Dockerfile agent-execution
cd agent-execution
AGENT_E2E_DOCKER=1 cargo test --locked -p agent-tool-gateway --test docker_e2e -- --ignored --nocapture
```

The Docker suite owns its containers and binds daemon ports on host loopback.
It requires Docker with `NET_ADMIN` and checks guest health after the shared
firewall loads. It runs the Gateway over Native port sessions and the command
bridge and uses a synthetic loopback site inside the guest. Set
`AGENT_E2E_IMAGE` to use a different local image tag.

The [implementation plan](../implementation_plan.md#verification-plan) lists
the acceptance matrix. The existing protocol and Gateway tests cover Native
idempotency, command replay, authentication and SSE contracts. The Docker suite
adds real Chromium and X11, staged commands, artifacts, clipboard and capture
modes, service restart recovery, and the three guest accounts. It drives the
browser through X11 with CDP detached to verify the egress proxy and managed
`file://` policy. The Docker backend simulates the SPACE control plane and
sandbox lifecycle.

For Firecracker verification, use an authorized bench with the immutable
agent-sandbox release registered. The typed smoke checks boot ordering,
workload limits, and durable suspend/restore of the desktop services. Configure
the Native smoke runner for that bench and run from the repository root:

```sh
SPACE_SMOKE_API_SURFACE=native E2B_TEMPLATE="agent-sandbox@${AGENT_SANDBOX_CONTENT_HASH}" \
  uv run --frozen -m space_smoke run native.agent_sandbox_desktop_restore
```

## SPACE client

`SpaceConfig::from_env` loads `SPACE_API_URL`, `SPACE_DATA_PLANE_URL`, and
`SPACE_API_TOKEN`. The URLs default to `http://127.0.0.1:8080` and
`http://127.0.0.1:8090`. HTTPS is required outside loopback. Explicit URL path
prefixes are supported. Every attachment URL must match the configured data
plane and the exact session route.

Create a command with a stable idempotency key, then attach using
`attach_command_events` or `collect_command_output`. The latter resumes with
the last event ID and reports whether the exit came from SSE or process lookup.
Use `output_complete` and `truncation_reasons` to distinguish lost output,
server truncation, and the caller's capture limit.

Call `prepare_port_session` before dispatch with the current lease and a
stable key for the next creation attempt. It compares both the session and
attachment expiry against a 60-second margin. Before a write, `proxy_request`
requires the same margin and returns `RenewalRequired` if either expiry is
too close. Once a request is sent it
returns the upstream response directly, including guest 401 or 404 responses.
HTTP callers can use `reqwest::Response::upgrade` with a WebSocket handshake.

## Run the local simulator

```sh
MOCK_SPACE_API_TOKEN=mock-local-token cargo run -p agent-mock-space --locked
```

The simulator listens on `127.0.0.1:8080` by default. Set
`MOCK_SPACE_LISTEN` to pick another loopback port and
`MOCK_SPACE_DISABLE_PORT_SESSIONS=1` to simulate disabled port sessions.
Programmatic tests can serve `control_plane` and `data_plane` on separate
listeners or use the combined `router`.

Use the local backend with trusted fixtures. Commands run with the current
OS user's privileges and get a per-sandbox temporary directory. The simulator
emulates lifecycle and network-policy state for API testing.

The Docker backend assigns one caller-provisioned Linux test container per
sandbox. Configure the container name or ID and its guest-port to loopback
address map through `DockerTarget::new`. The harness owns container cleanup.
The container needs the selected guest account, its home and workspace, GNU
file utilities, `setsid`, and `/bin/kill`.

For the Docker adapter contract test, use a disposable Linux fixture with a
`user` account and an HTTP server serving `/home/user/workspace` on guest
port 891. Put the container ID in `AGENT_MOCK_DOCKER_CONTAINER` and its
published loopback address in `AGENT_MOCK_DOCKER_HTTP_ADDR`.

```sh
cargo test -p agent-mock-space --features docker-tests --test native_contract \
  docker_backend_routes_commands_files_signals_and_ports_to_the_container
```

The Linux gateway test uses a disposable Linux fixture with `user`,
`python3`, `prlimit`, and an existing `/home/user/workspace`. Set
`AGENT_GATEWAY_DOCKER_CONTAINER` to the container ID.

```sh
cargo test -p agent-tool-gateway --features docker-tests --test phase3 \
  linux_guest_applies_prlimit_and_oom_priority_to_run_code
```
