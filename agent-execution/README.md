# Agent execution for SPACE

This Cargo workspace implements phases 1 through 3 of the
[implementation plan](../implementation_plan.md). It uses Rust 1.100.0 and
builds independently of the SPACE server workspace.

| Crate | Responsibility |
| --- | --- |
| `agent-sandbox-protocol` | Typed tool inputs, result envelopes, artifacts and lifecycle states |
| `agent-tool-gateway` | SQLite workspaces, artifact storage, audit, and `run_code` over HTTP and MCP |
| `agent-space-client` | Native v1 sandbox, operation, command, process, file and port APIs |
| `agent-mock-space` | HTTP and SSE simulator with local process and Docker execution backends |

## Build and verify

Run the first block from `agent-execution/`.

```sh
```

Run `cargo run -p agent-tool-gateway --bin export-schemas --locked` to regenerate
the four files in `schemas/`. The contract tests bind ephemeral loopback ports
and check the wire format against SPACE's M1 OpenAPI baseline and its
network-policy fixture. Run `cargo arch` from the SPACE repository root.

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
| `GET /v1/tools/schemas` | Run-code input and tool-result schemas |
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
```

| Setting | Default or effect |
| --- | --- |
| `GATEWAY_LISTEN` | `127.0.0.1:8787` |
| `GATEWAY_DATA_DIR` | `.agent-gateway`, with one gateway process per directory |
| `SPACE_TEMPLATE` | `code-runtime:latest` |
| `GATEWAY_WORKSPACE_TOPOLOGY` | `unified`. Select `isolated_by_tool` for code and UI roles |
| `SPACE_CODE_TEMPLATE`, `SPACE_UI_TEMPLATE` | Optional template overrides for isolated roles |
| `GATEWAY_NETWORK_POLICY`, `GATEWAY_UI_NETWORK_POLICY` | Native V1 policy JSON with default-deny egress |
| `GATEWAY_MAX_WORKSPACES`, `GATEWAY_MAX_PARALLEL_CALLS` | 16 workspaces and 8 concurrent calls |
| `GATEWAY_MAX_OUTPUT_BYTES`, `GATEWAY_MAX_ARTIFACT_BYTES` | 1 MiB combined output and 32 MiB per import or collection |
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
  docker_backend_routes_commands_files_signals_and_ports_to_the_container
```

The Linux gateway test uses a disposable Linux fixture with `user`,
`python3`, `prlimit`, and an existing `/home/user/workspace`. Set
`AGENT_GATEWAY_DOCKER_CONTAINER` to the container ID.

```sh
  linux_guest_applies_prlimit_and_oom_priority_to_run_code
```
