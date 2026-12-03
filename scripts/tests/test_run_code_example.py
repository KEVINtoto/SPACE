"""Regression checks for examples/run_code.py against a local fake SPACE API."""

from contextlib import contextmanager
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import threading
import unittest


SOURCE = Path(__file__).resolve().parents[2] / "examples" / "run_code.py"
spec = importlib.util.spec_from_file_location("run_code_example", SOURCE)
example = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = example  # dataclasses resolve annotations through sys.modules
spec.loader.exec_module(example)

SANDBOX = "sbx_00000000-0000-4000-8000-000000000001"
SESSION = "proc_00000000-0000-4000-8000-000000000002"
OPERATION = "op_00000000-0000-4000-8000-000000000003"
COMMANDS = f"/v1/sandboxes/{SANDBOX}/commands"
EVENTS = f"/v1/sessions/{SESSION}/events"
MANAGEMENT_TOKEN = "management-token"
SESSION_TOKEN = "session-token"


def handle(events_url=EVENTS):
    return {
        "session_id": SESSION,
        "sandbox_id": SANDBOX,
        "state": "pending",
        "attach": {
            "url": f"/v1/sessions/{SESSION}",
            "events_url": events_url,
            "token": SESSION_TOKEN,
            "expires_at": "2026-12-01T00:00:00Z",
            "token_transport": ["authorization_header"],
        },
        "created_at": "2026-12-01T00:00:00Z",
        "updated_at": "2026-12-01T00:00:00Z",
        "expires_at": None,
    }


def sse(*frames, command=True):
    lines = []
    if command:
        lines.append(f"event: command\ndata: {json.dumps({'type': 'command', 'command': handle()})}\n\n")
    for frame in frames:
        lines.append(f"data: {json.dumps(frame)}\n\n")
    return 200, {"Content-Type": "text/event-stream"}, "".join(lines).encode()


def out(kind, seq, data):
    return {"type": kind, "seq": seq, "data_base64": base64.b64encode(data).decode()}


STARTED = {"type": "process_started", "process_id": "pid-1", "pid": 42}


def exited(code=0, status="exited"):
    return {"type": "process_exited", "process_id": "pid-1", "exit_code": code, "status": status}


def not_running(state="suspended"):
    return 409, {}, {
        "code": "conflict",
        "message": f"sandbox is {state}, not running",
        "request_id": None,
        "retryable": False,
        "details": [
            {"key": "reason", "value": "sandbox_not_running"},
            {"key": "state", "value": state},
            {"key": "wake", "value": f"POST /v1/sandboxes/{SANDBOX}:wake"},
        ],
    }


@contextmanager
def server(route):
    calls = []

    class Handler(BaseHTTPRequestHandler):
        def handle_request(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            calls.append((self.command, self.path, dict(self.headers), json.loads(body) if body else None))
            status, headers, payload = route(self.command, self.path, len(calls))
            if isinstance(payload, dict):
                payload = json.dumps(payload).encode()
                headers = {"Content-Type": "application/json", **headers}
            self.send_response(status)
            for key, value in headers.items():
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST = handle_request

        def log_message(self, *_):
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    worker = threading.Thread(target=httpd.serve_forever, daemon=True)
    worker.start()
    try:
        origin = f"http://127.0.0.1:{httpd.server_port}"
        yield example.RunCodeClient(origin, origin, MANAGEMENT_TOKEN, sleep=lambda _: None), calls
    finally:
        httpd.shutdown()
        httpd.server_close()
        worker.join()


def posts(calls, path=COMMANDS):
    return [call for call in calls if call[0] == "POST" and call[1] == path]


class RunCodeExampleTests(unittest.TestCase):
    def test_create_and_attach_in_one_request(self):
        def route(method, path, _):
            return sse(STARTED, out("stdout", 0, b"42\n"), out("stderr", 0, b"warn\n"), exited())

        with server(route) as (client, calls):
            result = client.run_code(SANDBOX, "print(6 * 7)", timeout_seconds=30, cwd="/home/user/workspace")

        self.assertEqual((result.exit_code, result.status, result.stdout, result.stderr), (0, "exited", "42\n", "warn\n"))
        self.assertEqual((result.session_id, result.stream_opens), (SESSION, 1))
        self.assertTrue(result.output_complete)
        self.assertFalse(result.truncated)
        self.assertEqual(len(calls), 1)
        _, _, headers, body = calls[0]
        self.assertEqual(headers["Accept"], "text/event-stream")
        self.assertEqual(headers["Authorization"], f"Bearer {MANAGEMENT_TOKEN}")
        self.assertTrue(headers["Idempotency-Key"])
        self.assertEqual((body["timeout"], body["cwd"]), ("30s", "/home/user/workspace"))

    def test_launcher_runs_the_snippet_from_a_file(self):
        code = "import sys\nprint('ok', sys.argv[0].endswith('.py'))\n" + "x = 1\n" * 30000
        argv = example._launcher_argv("python", code)
        self.assertGreater(len(argv), 5, "a large snippet should span several argv chunks")
        self.assertLessEqual(example._argv_bytes(argv), example.ARGV_LIMIT)
        argv[0] = sys.executable
        completed = subprocess.run(argv, capture_output=True, text=True, timeout=30, check=False)
        self.assertEqual((completed.returncode, completed.stdout), (0, "ok True\n"), completed.stderr)

        shell = subprocess.run(
            [sys.executable, *example._launcher_argv("bash", "echo hi; exit 3")[1:]],
            capture_output=True, text=True, timeout=30, check=False,
        )
        self.assertEqual((shell.returncode, shell.stdout), (3, "hi\n"))

    def test_json_handle_falls_back_to_a_separate_attach(self):
        def route(method, path, _):
            if method == "POST":
                return 201, {}, handle()
            return sse(out("stdout", 0, b"hi"), exited(), command=False)

        with server(route) as (client, calls):
            result = client.run_code(SANDBOX, "print('hi')")

        self.assertEqual((result.stdout, result.session_id), ("hi", SESSION))
        self.assertEqual([(method, path) for method, path, _, _ in calls], [("POST", COMMANDS), ("GET", EVENTS)])
        self.assertEqual(calls[1][2]["Authorization"], f"Bearer {SESSION_TOKEN}")

    def test_dropped_stream_is_recovered_by_replaying_the_same_create(self):
        def route(method, path, count):
            if count == 1:
                return sse(STARTED, out("stdout", 0, b"first "))  # ends without an exit
            return sse(out("stdout", 0, b"first "), out("stdout", 1, b"second"), exited(code=1))

        with server(route) as (client, calls):
            result = client.run_code(SANDBOX, "print(1)")

        first, second = posts(calls)
        self.assertEqual(first[2]["Idempotency-Key"], second[2]["Idempotency-Key"])
        self.assertEqual(first[3], second[3])
        self.assertEqual((result.exit_code, result.stdout, result.stream_opens), (1, "first second", 2))
        self.assertFalse(result.output_complete, "output written while detached is not replayed")

    def test_suspended_sandbox_is_woken_and_the_command_retried(self):
        def route(method, path, count):
            if method == "POST" and path == COMMANDS:
                return not_running() if count == 1 else sse(STARTED, out("stdout", 0, b"up"), exited())
            if path == f"/v1/sandboxes/{SANDBOX}:wake":
                return 202, {}, {"operation_id": OPERATION, "sandbox_id": SANDBOX}
            if path == f"/v1/operations/{OPERATION}":
                return 200, {}, {"id": OPERATION, "state": "running" if count == 3 else "succeeded"}
            if path.startswith(f"/v1/sandboxes/{SANDBOX}/processes"):
                return 200, {}, {"data": []}
            return 404, {}, {"code": "not_found", "message": path, "retryable": False, "details": []}

        with server(route) as (client, calls):
            result = client.run_code(SANDBOX, "print('up')")

        self.assertTrue(result.woke_sandbox)
        self.assertEqual(result.stdout, "up")
        wake = posts(calls, f"/v1/sandboxes/{SANDBOX}:wake")
        self.assertEqual(len(wake), 1)
        self.assertTrue(wake[0][2]["Idempotency-Key"])
        first, second = posts(calls)
        self.assertNotEqual(
            first[2]["Idempotency-Key"], second[2]["Idempotency-Key"],
            "a rejected create made no command, so the retry takes a fresh key",
        )

    def test_a_sandbox_that_stays_suspended_is_reported(self):
        def route(method, path, _):
            if path == COMMANDS:
                return not_running()
            if path.endswith(":wake"):
                return 409, {}, {"code": "conflict", "message": "x", "retryable": False, "details": []}
            return 404, {}, {}

        with server(route) as (client, _):
            with self.assertRaises(example.ApiError) as raised:
                client.run_code(SANDBOX, "1")
        self.assertEqual(raised.exception.details["reason"], "sandbox_not_running")

    def test_output_keeps_head_and_tail_within_the_budget(self):
        payload = b"A" * 5000 + b"B" * 5000

        def route(*_):
            return sse(out("stdout", 0, payload), exited())

        with server(route) as (client, _):
            result = client.run_code(SANDBOX, "x", max_output_bytes=200)

        self.assertTrue(result.truncated)
        self.assertEqual(result.stdout_bytes, 10000)
        self.assertTrue(result.stdout.startswith("A" * 50))
        self.assertTrue(result.stdout.endswith("B" * 50))
        self.assertIn("[... 9900 bytes omitted ...]", result.stdout)

    def test_ended_session_is_a_lost_command(self):
        def route(*_):
            return 409, {}, {
                "code": "conflict", "message": "session ended", "request_id": None, "retryable": False,
                "details": [{"key": "reason", "value": "session_ended"}],
            }

        with server(route) as (client, _):
            with self.assertRaises(example.CommandLost):
                client.run_code(SANDBOX, "1")

    def test_non_retryable_stream_error_is_raised(self):
        def route(*_):
            return sse({"type": "error", "code": "internal", "message": "boom", "retryable": False})

        with server(route) as (client, _):
            with self.assertRaisesRegex(example.RunCodeError, "boom"):
                client.run_code(SANDBOX, "1")

    def test_session_token_is_never_sent_to_another_origin(self):
        def route(method, path, _):
            return 201, {}, handle(events_url=f"https://elsewhere.example.test{EVENTS}")

        with server(route) as (client, calls):
            with self.assertRaisesRegex(example.RunCodeError, "unexpected events URL"):
                client.run_code(SANDBOX, "1")
        self.assertEqual([method for method, *_ in calls], ["POST"])

    def test_oversized_code_is_refused_before_any_request(self):
        with server(lambda *_: (500, {}, {})) as (client, calls):
            with self.assertRaises(example.CodeTooLarge):
                client.run_code(SANDBOX, "x" * 300_000)
        self.assertEqual(calls, [])


if __name__ == "__main__":
    unittest.main()
