#!/usr/bin/env python3
"""Run a code snippet in an existing SPACE sandbox, as an agent tool gateway would.

Standard library only. One call to `RunCodeClient.run_code` does what an agent's
`run_code` tool needs:

- Creates the command and attaches to its output in one request
  (`Accept: text/event-stream`). A deployment that answers with the JSON handle
  instead gets the ordinary separate attach.
- Recovers a dropped stream by resending the create with the same
  `Idempotency-Key` and body, which returns the same command with a fresh
  attachment. Output produced while detached is not replayed, so the result
  says when output may be incomplete.
- Wakes a sandbox its idle policy suspended: the `409` `sandbox_not_running`
  answer names `POST /v1/sandboxes/{id}:wake`, which this makes, polls, and
  then retries.
- Keeps at most `max_output_bytes` of each stream (the start and the end) and
  reports how much it dropped.

The snippet travels base64-encoded in the command's argv and a short Python
launcher in the guest writes it to a temporary file before running it, so the
guest needs `python3` and the snippet must fit the API's argv limit
(`MAX_CODE_BYTES`). The temporary file stays in the guest's temp directory.

Run one snippet from a shell (code on stdin, result as JSON on stdout):
    export SPACE_API_URL=... SPACE_DATA_PLANE_URL=... SPACE_API_TOKEN=...
    printf 'print(6 * 7)\\n' | python3 examples/run_code.py sbx_...
"""

from __future__ import annotations

import argparse
import base64
from dataclasses import asdict, dataclass
import json
import os
import re
import socket
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener
import uuid

REQUEST_TIMEOUT = 30
# A stream silent for this long is treated as dropped and reattached.
STREAM_IDLE_TIMEOUT = 60
WAKE_TIMEOUT = 300
MAX_RETRY_AFTER = 30
DEFAULT_MAX_OUTPUT_BYTES = 64 * 1024
# The API caps a command's argv at 262,144 UTF-8 bytes including separators;
# Linux caps one argument at 128 KiB, so the payload is split into chunks.
ARGV_LIMIT = 262_144
ARGV_CHUNK = 64 * 1024
SANDBOX_ID = re.compile(r"sbx_[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
SESSION_ID = re.compile(r"proc_[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
TERMINAL_OPERATION_STATES = {"failed", "canceled", "expired"}

# language -> (interpreter, file suffix)
LANGUAGES = {
    "python": ("python3", ".py"),
    "bash": ("bash", ".sh"),
    "node": ("node", ".js"),
}

LAUNCHER = """\
import base64, os, sys, tempfile
suffix, interpreter, *chunks = sys.argv[1:]
fd, path = tempfile.mkstemp(prefix="run-code-", suffix=suffix)
with os.fdopen(fd, "wb") as handle:
    handle.write(base64.b64decode("".join(chunks)))
os.execvp(interpreter, [interpreter, path])
"""


def _launcher_argv(language, code):
    interpreter, suffix = LANGUAGES[language]
    encoded = base64.b64encode(code.encode()).decode()
    chunks = [encoded[i:i + ARGV_CHUNK] for i in range(0, len(encoded), ARGV_CHUNK)] or [""]
    return ["python3", "-c", LAUNCHER, suffix, interpreter, *chunks]


def _argv_bytes(argv):
    return sum(len(arg.encode()) for arg in argv) + len(argv) - 1


# The largest snippet whose launcher argv fits the API's limit.
MAX_CODE_BYTES = (ARGV_LIMIT - _argv_bytes(_launcher_argv("python", "")) - ARGV_LIMIT // ARGV_CHUNK) * 3 // 4


class RunCodeError(Exception):
    """The command could not be run or its outcome could not be read."""


class CodeTooLarge(RunCodeError):
    pass


class _DeadlineExpired(RunCodeError):
    pass


class _StaleAttachment(RunCodeError):
    """The separate attach was refused; a replay mints a fresh token."""


class CommandLost(RunCodeError):
    """The command was created, but its outcome can no longer be read."""


class RunCodeTimeout(RunCodeError):
    def __init__(self, message, partial):
        super().__init__(message)
        self.partial = partial


class ApiError(RunCodeError):
    def __init__(self, status, body, retry_after=None):
        self.status = status
        self.body = body if isinstance(body, dict) else {}
        # The management API puts the envelope at the top level; the data
        # plane nests it under "error".
        envelope = self.body.get("error") if isinstance(self.body.get("error"), dict) else self.body
        self.code = envelope.get("code")
        self.retryable = envelope.get("retryable") is True
        self.details = {
            item.get("key"): item.get("value")
            for item in envelope.get("details") or []
            if isinstance(item, dict)
        }
        self.retry_after = retry_after
        super().__init__(f"HTTP {status} {self.code}: {envelope.get('message', '')}".rstrip())

    @property
    def transient(self):
        return self.retryable or self.status in {429, 502, 503, 504}


class _Capture:
    """Keeps the first and last bytes of a stream within a byte budget."""

    def __init__(self, limit):
        self.head_limit = limit // 2
        self.tail_limit = limit - self.head_limit
        self.head = bytearray()
        self.tail = bytearray()
        self.total = 0

    def add(self, data):
        self.total += len(data)
        room = self.head_limit - len(self.head)
        if room > 0:
            self.head += data[:room]
            data = data[room:]
        if data and self.tail_limit:
            self.tail += data
            excess = len(self.tail) - self.tail_limit
            if excess > 0:
                del self.tail[:excess]

    @property
    def truncated(self):
        return self.total > len(self.head) + len(self.tail)

    def text(self):
        if not self.truncated:
            return (self.head + self.tail).decode("utf-8", errors="replace")
        omitted = self.total - len(self.head) - len(self.tail)
        return (
            self.head.decode("utf-8", errors="replace")
            + f"\n[... {omitted} bytes omitted ...]\n"
            + self.tail.decode("utf-8", errors="replace")
        )


@dataclass(frozen=True)
class RunResult:
    sandbox_id: str
    session_id: str
    process_id: str | None
    exit_code: int
    # exited, signaled, timed_out or unknown (open set: tolerate new values).
    status: str
    stdout: str
    stderr: str
    stdout_bytes: int
    stderr_bytes: int
    truncated: bool
    # False when the stream dropped after the command started: output written
    # while detached is not replayed.
    output_complete: bool
    woke_sandbox: bool
    stream_opens: int


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def _validate_origin(name, value):
    parsed = urlsplit(value)
    if (
        parsed.scheme not in {"http", "https"} or not parsed.hostname
        or parsed.username is not None or parsed.password is not None
        or parsed.path not in {"", "/"} or parsed.query or parsed.fragment
    ):
        raise ValueError(f"{name} must be an HTTP(S) origin without credentials or a path")
    parsed.port  # Reject malformed port numbers.
    if parsed.scheme == "http" and parsed.hostname not in {"127.0.0.1", "localhost", "::1"}:
        raise ValueError(f"{name} requires HTTPS; plain HTTP is only allowed on loopback")
    return value.rstrip("/")


def _retry_after(headers):
    try:
        return min(MAX_RETRY_AFTER, max(0, int(headers.get("Retry-After", ""))))
    except ValueError:
        return None


def _sse_frames(response):
    """Yield the JSON `data` of each SSE event; ignore other fields and comments."""
    data = []
    for line in response:
        line = line.rstrip(b"\r\n")
        if not line:
            if data:
                frame = json.loads(b"\n".join(data))
                data = []
                if isinstance(frame, dict):
                    yield frame
            continue
        field, _, value = line.partition(b":")
        if field == b"data":
            data.append(value[1:] if value.startswith(b" ") else value)


class RunCodeClient:
    def __init__(self, api_url, data_plane_url, token, *, sleep=time.sleep, clock=time.monotonic):
        if not token or not token.strip():
            raise ValueError("A SPACE API token is required")
        self.api_url = _validate_origin("api_url", api_url)
        self.data_plane_url = _validate_origin("data_plane_url", data_plane_url)
        self._token = token
        # Never send tokens through an inherited proxy or a redirect.
        self._http = build_opener(ProxyHandler({}), _NoRedirect())
        self._sleep = sleep
        self._clock = clock

    @classmethod
    def from_environment(cls):
        return cls(
            os.environ.get("SPACE_API_URL", "http://127.0.0.1:8080"),
            os.environ.get("SPACE_DATA_PLANE_URL", "http://127.0.0.1:8090"),
            os.environ.get("SPACE_API_TOKEN", ""),
        )

    # ── HTTP ────────────────────────────────────────────────────────────────

    def _open(self, method, url, *, token, body=None, key=None, accept="application/json", timeout=REQUEST_TIMEOUT):
        headers = {"Authorization": f"Bearer {token}", "Accept": accept}
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body).encode()
        if key is not None:
            headers["Idempotency-Key"] = key
        request = Request(url, data=data, headers=headers, method=method)
        try:
            return self._http.open(request, timeout=timeout)
        except HTTPError as error:
            with error:
                raw = error.read(65536)
            try:
                parsed = json.loads(raw)
            except ValueError:
                parsed = {"message": raw.decode("utf-8", errors="replace")[:512]}
            raise ApiError(error.code, parsed, _retry_after(error.headers)) from None

    def _api_json(self, method, path, *, body=None, key=None):
        with self._open(method, self.api_url + path, token=self._token, body=body, key=key) as response:
            result = json.load(response)
        if not isinstance(result, dict):
            raise RunCodeError(f"{method} {path} did not return a JSON object")
        return result

    # ── Wake ────────────────────────────────────────────────────────────────

    def wake(self, sandbox_id, deadline):
        """Wake the sandbox through `:wake` and wait until it accepts commands."""

        path = f"/v1/sandboxes/{quote(sandbox_id, safe='')}"
        key = f"run-code-wake-{uuid.uuid4().hex}"
        while True:
            try:
                accepted = self._api_json("POST", f"{path}:wake", key=key)
                break
            except ApiError as error:
                if error.status == 409:
                    return  # Already running or already being woken.
                if not error.transient:
                    raise
                self._pause(error.retry_after, deadline)
        operation_id = accepted.get("operation_id")
        if not isinstance(operation_id, str) or not operation_id.startswith("op_"):
            raise RunCodeError("wake did not return an operation")
        while True:
            state = self._api_json("GET", f"/v1/operations/{quote(operation_id, safe='')}").get("state")
            if state == "succeeded":
                break
            if state in TERMINAL_OPERATION_STATES:
                raise RunCodeError(f"wake operation {operation_id} ended {state}")
            self._pause(1, deadline)
        # Same readiness read as the tutorial: the agent answers a process list.
        self._api_json("GET", f"{path}/processes?limit=1")

    def _pause(self, seconds, deadline):
        remaining = deadline - self._clock()
        if remaining <= 0:
            raise _DeadlineExpired("deadline expired")
        self._sleep(min(seconds if seconds is not None else 1, remaining))

    # ── run_code ────────────────────────────────────────────────────────────

    def run_code(
        self,
        sandbox_id,
        code,
        *,
        language="python",
        timeout_seconds=60,
        cwd=None,
        env=None,
        max_output_bytes=DEFAULT_MAX_OUTPUT_BYTES,
        idempotency_key=None,
        max_stream_opens=8,
        max_wakes=1,
    ):
        """Run `code` and return a `RunResult`.

        Passing the same `idempotency_key` and arguments again within 24 hours
        returns the same command instead of running it twice.
        """

        if not SANDBOX_ID.fullmatch(sandbox_id):
            raise ValueError("sandbox_id is not a SPACE sandbox ID")
        if language not in LANGUAGES:
            raise ValueError(f"language must be one of {sorted(LANGUAGES)}")
        if not isinstance(timeout_seconds, int) or timeout_seconds < 1:
            raise ValueError("timeout_seconds must be a positive integer")
        argv = _launcher_argv(language, code)
        if _argv_bytes(argv) > ARGV_LIMIT:
            raise CodeTooLarge(f"code exceeds what one command carries (about {MAX_CODE_BYTES} bytes)")
        body = {"command": argv, "timeout": f"{timeout_seconds}s"}
        if cwd is not None:
            body["cwd"] = cwd
        if env:
            body["env"] = dict(env)

        key = idempotency_key or f"run-code-{uuid.uuid4().hex}"
        # The server kills the command at its timeout; leave room to read the exit.
        deadline = self._clock() + timeout_seconds + REQUEST_TIMEOUT
        stdout, stderr = _Capture(max_output_bytes // 2), _Capture(max_output_bytes - max_output_bytes // 2)
        try:
            return self._run(sandbox_id, body, key, deadline, stdout, stderr, max_stream_opens, max_wakes)
        except _DeadlineExpired:
            raise RunCodeTimeout(
                "run_code deadline expired before the command exited",
                {"stdout": stdout.text(), "stderr": stderr.text()},
            ) from None

    def _run(self, sandbox_id, body, key, deadline, stdout, stderr, max_stream_opens, max_wakes):
        state = {"session_id": None, "process_id": None, "started": False, "complete": True}
        last_seq = {"stdout": -1, "stderr": -1}
        wakes = opens = 0
        while True:
            if self._clock() >= deadline:
                raise _DeadlineExpired("deadline expired")
            if opens >= max_stream_opens:
                raise CommandLost("the command's stream kept dropping; giving up")
            opens += 1
            if state["started"]:
                # Anything written while detached is not replayed.
                state["complete"] = False
            try:
                response = self._open_command_stream(sandbox_id, body, key, state)
            except _StaleAttachment:
                continue
            except ApiError as error:
                if error.details.get("reason") == "sandbox_not_running" and error.details.get("wake"):
                    if wakes >= max_wakes:
                        raise
                    wakes += 1
                    started = self._clock()
                    self.wake(sandbox_id, started + WAKE_TIMEOUT)
                    # Time spent waking does not count against the command.
                    deadline += self._clock() - started
                    if state["session_id"] is None:
                        # No command was created; a fresh key cannot run it twice.
                        key = f"run-code-{uuid.uuid4().hex}"
                    continue
                if error.details.get("reason") == "session_ended":
                    raise CommandLost("the command's session ended; its outcome cannot be read") from error
                if error.status == 404 and state["session_id"] is not None:
                    raise CommandLost("the command's outcome is no longer retained") from error
                if error.transient:
                    self._pause(error.retry_after, deadline)
                    continue
                raise
            except (URLError, socket.timeout, ConnectionError):
                self._pause(1, deadline)
                continue

            try:
                with response:
                    exited = self._consume(response, state, last_seq, stdout, stderr, deadline)
            except (URLError, socket.timeout, ConnectionError, ValueError):
                exited = None
            if exited is not None:
                return RunResult(
                    sandbox_id=sandbox_id,
                    session_id=state["session_id"],
                    process_id=exited.get("process_id") or state["process_id"],
                    exit_code=exited.get("exit_code"),
                    status=exited.get("status") or "unknown",
                    stdout=stdout.text(),
                    stderr=stderr.text(),
                    stdout_bytes=stdout.total,
                    stderr_bytes=stderr.total,
                    truncated=stdout.truncated or stderr.truncated,
                    output_complete=state["complete"],
                    woke_sandbox=wakes > 0,
                    stream_opens=opens,
                )

    def _open_command_stream(self, sandbox_id, body, key, state):
        """Create (or replay) the command, preferring its event stream in the answer."""

        path = f"/v1/sandboxes/{quote(sandbox_id, safe='')}/commands"
        response = self._open(
            "POST", self.api_url + path, token=self._token, body=body, key=key,
            accept="text/event-stream", timeout=STREAM_IDLE_TIMEOUT,
        )
        if response.headers.get_content_type() == "text/event-stream":
            return response
        # The deployment answered with the JSON handle: attach separately.
        with response:
            handle = json.load(response)
        session_id = handle.get("session_id") if isinstance(handle, dict) else None
        if isinstance(session_id, str) and SESSION_ID.fullmatch(session_id):
            state["session_id"] = session_id
        return self._attach(handle)

    def _attach(self, handle):
        session_id = handle.get("session_id") if isinstance(handle, dict) else None
        attach = handle.get("attach") if isinstance(handle, dict) else None
        if not isinstance(session_id, str) or not SESSION_ID.fullmatch(session_id) or not isinstance(attach, dict):
            raise RunCodeError("command handle has no session or attachment")
        events_path = f"/v1/sessions/{session_id}/events"
        if attach.get("events_url") not in {events_path, self.data_plane_url + events_path}:
            raise RunCodeError("unexpected events URL; refusing to send the session token elsewhere")
        token = attach.get("token")
        if not isinstance(token, str) or not token:
            raise RunCodeError("command attachment token is missing")
        try:
            stream = self._open(
                "GET", self.data_plane_url + events_path, token=token,
                accept="text/event-stream", timeout=STREAM_IDLE_TIMEOUT,
            )
        except ApiError as error:
            if error.status in {401, 403}:
                raise _StaleAttachment("attachment token refused") from error
            raise
        return _HandleThenStream(handle, stream)

    def _consume(self, response, state, last_seq, stdout, stderr, deadline):
        """Read frames until the process exits (its frame) or the stream ends (None)."""

        for frame in response_frames(response):
            kind = frame.get("type")
            if kind == "command":
                command = frame.get("command")
                if isinstance(command, dict) and isinstance(command.get("session_id"), str):
                    state["session_id"] = command["session_id"]
            elif kind == "process_started":
                state["started"] = True
                state["process_id"] = frame.get("process_id")
            elif kind in ("stdout", "stderr"):
                state["started"] = True
                seq = frame.get("seq")
                if isinstance(seq, int):
                    if seq <= last_seq[kind]:
                        continue
                    last_seq[kind] = seq
                data = base64.b64decode(frame.get("data_base64", ""), validate=True)
                (stdout if kind == "stdout" else stderr).add(data)
            elif kind == "process_exited":
                if type(frame.get("exit_code")) is not int:
                    raise RunCodeError("process_exited frame has no exit code")
                return frame
            elif kind == "resync_required":
                state["complete"] = False
            elif kind == "error":
                if frame.get("retryable") is True:
                    return None
                raise RunCodeError(f"command stream error {frame.get('code')}: {frame.get('message', '')}")
            elif kind == "closed":
                return None
            # attached, backend_reconnecting/reconnected and unknown frames: ignore.
            if self._clock() >= deadline:
                return None
        return None


class _HandleThenStream:
    """A separately attached stream, led by the handle as a `command` frame."""

    def __init__(self, handle, stream):
        self.handle = handle
        self.stream = stream

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.stream.close()


def response_frames(response):
    if isinstance(response, _HandleThenStream):
        yield {"type": "command", "command": response.handle}
        yield from _sse_frames(response.stream)
    else:
        yield from _sse_frames(response)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("sandbox_id")
    parser.add_argument("--language", choices=sorted(LANGUAGES), default="python")
    parser.add_argument("--timeout", type=int, default=60, help="command timeout in seconds")
    parser.add_argument("--cwd")
    parser.add_argument("--max-output-bytes", type=int, default=DEFAULT_MAX_OUTPUT_BYTES)
    args = parser.parse_args(argv)
    try:
        client = RunCodeClient.from_environment()
        result = client.run_code(
            args.sandbox_id, sys.stdin.read(), language=args.language,
            timeout_seconds=args.timeout, cwd=args.cwd, max_output_bytes=args.max_output_bytes,
        )
    except (RunCodeError, ValueError) as error:
        print(f"run_code failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(asdict(result), indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
