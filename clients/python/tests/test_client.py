"""Unit tests for MercuryClient and SSE parsing."""
from __future__ import annotations

from pathlib import Path
import sys

CLIENT_ROOT = Path(__file__).resolve().parents[1]
if str(CLIENT_ROOT) not in sys.path:
    sys.path.insert(0, str(CLIENT_ROOT))

import http.server
import json
import threading
import unittest
from urllib.error import HTTPError

from mercury_client.client import Event, MercuryClient
from mercury_client.errors import (
    MercuryAPIError,
    MercuryApprovalRequired,
    MercuryClarificationRequired,
    MercuryConnectionError,
)


class MockGatewayHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802
        if self.path.startswith("/api/sessions/session-123"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"id":"session-123","title":"Test Session"}\n')
            return

        if self.path.startswith("/v1/runs/run-123/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            payload = (
                b": keepalive\n"
                b"id: cursor_1\n"
                b"event: run.started\n"
                b'data: {"run_id":"run-123","type":"run.started"}\n\n'
                b"id: cursor_2\n"
                b"event: message.delta\n"
                b'data: {"text":"hello"}\n\n'
                b"id: cursor_3\n"
                b"event: run.completed\n"
                b'data: {"status":"completed","output":"hello world"}\n\n'
            )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-123"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"completed","output":"hello world","receipt":{"status":"terminal"}}\n')
            return

        if self.path.startswith("/v1/capabilities"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"run_approval":true,"skills":true,"toolsets":true}\n')
            return

        if self.path.startswith("/v1/toolsets"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'[{"name":"terminal","enabled":true},{"name":"web","enabled":false}]\n')
            return

        if self.path.startswith("/v1/skills"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'[{"id":"catalog:notes","name":"notes"}]\n')
            return

        self.send_response(404)
        self.end_headers()

    def do_POST(self):  # noqa: N802
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length) if length > 0 else b""

        if self.path.startswith("/api/sessions"):
            self.send_response(201)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"id":"session-new","title":"Created Session"}\n')
            return

        if self.path.startswith("/v1/runs/run-123/stop"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"ok"}\n')
            return

        if self.path.startswith("/v1/runs/run-123/approval"):
            data = json.loads(body.decode("utf-8"))
            if data.get("choice") == "deny":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"status":"denied"}\n')
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"resolved"}\n')
            return

        if self.path.startswith("/v1/runs/run-123/clarify"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"clarified"}\n')
            return

        if self.path.startswith("/v1/runs"):
            # If body has trigger error
            data = json.loads(body.decode("utf-8")) if body else {}
            if "fail_me" in data.get("input", ""):
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error":{"code":4000,"message":"Invalid request test","data":{"reason":"test_failure"}}}\n')
                return

            self.send_response(202)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"run_id":"run-123","session_id":"session-123","admission_id":"adm-123"}\n')
            return

        self.send_response(404)
        self.end_headers()

    def log_message(self, fmt: str, *args: object) -> None:
        pass


class TestMercuryClient(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockGatewayHandler)
        cls.port = cls.server.server_port
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()
        cls.thread.join(timeout=2)

    def setUp(self):
        self.client = MercuryClient(
            base_url=f"http://127.0.0.1:{self.port}",
            token="test-token",
            profile="test-profile",
        )

    def test_session_lifecycle(self):
        created = self.client.create_session(title="My Session", idempotency_key="key-1")
        self.assertEqual(created["id"], "session-new")

        fetched = self.client.get_session("session-123")
        self.assertEqual(fetched["id"], "session-123")
        self.assertEqual(fetched["title"], "Test Session")

    def test_run_start_and_poll(self):
        started = self.client.start_run("Hello world", session_id="session-123")
        self.assertEqual(started["run_id"], "run-123")
        self.assertEqual(started["admission_id"], "adm-123")

        poll = self.client.get_run("run-123")
        self.assertEqual(poll["status"], "completed")
        self.assertEqual(poll["output"], "hello world")

    def test_stream_events(self):
        events = list(self.client.stream_events("run-123"))
        self.assertEqual(len(events), 3)
        self.assertEqual(events[0].event, "run.started")
        self.assertEqual(events[0].id, "cursor_1")
        self.assertEqual(events[1].event, "message.delta")
        self.assertEqual(events[1].data["text"], "hello")
        self.assertEqual(events[2].event, "run.completed")

    def test_stop_run(self):
        res = self.client.stop_run("run-123")
        self.assertEqual(res["status"], "ok")

    def test_approval_and_clarify(self):
        app = self.client.respond_approval("run-123", "prompt-1", 1, choice="once")
        self.assertEqual(app["status"], "resolved")

        clar = self.client.respond_clarify("run-123", "req-1", 1, answer="answer-blue")
        self.assertEqual(clar["status"], "clarified")

    def test_capabilities_and_tools(self):
        caps = self.client.get_capabilities()
        self.assertTrue(caps.get("run_approval"))

        toolsets = self.client.get_toolsets()
        self.assertEqual(len(toolsets), 2)
        self.assertTrue(toolsets[0]["enabled"])

        skills = self.client.get_skills()
        self.assertEqual(len(skills), 1)

    def test_api_error_handling(self):
        with self.assertRaises(MercuryAPIError) as cm:
            self.client.start_run("fail_me")
        err = cm.exception
        self.assertEqual(err.status_code, 400)
        self.assertEqual(err.error_code, 4000)
        self.assertEqual(err.reason, "test_failure")
        self.assertIn("Invalid request test", err.message)

    def test_chat_helper(self):
        output = self.client.chat("Hello world", session_id="session-123")
        self.assertEqual(output, "hello world")


if __name__ == "__main__":
    unittest.main()
