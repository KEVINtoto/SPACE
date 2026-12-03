# Agent execution for SPACE

This Cargo workspace implements phases 1 and 2 of the
[implementation plan](../implementation_plan.md). It uses Rust 1.100.0 and
builds independently of the SPACE server workspace.

| Crate | Responsibility |
| --- | --- |
| `agent-sandbox-protocol` | Typed tool inputs, result envelopes, artifacts and lifecycle states |
| `agent-tool-gateway` | `export-schemas` binary |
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
