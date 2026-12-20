"""Unit tests for MercuryClient, live reconnect, SSE parsing, and approvals."""
from __future__ import annotations

from pathlib import Path
import sys

CLIENT_ROOT = Path(__file__).resolve().parents[1]
if str(CLIENT_ROOT) not in sys.path:
    sys.path.insert(0, str(CLIENT_ROOT))

import http.server
import json
import threading
import time
import unittest

from mercury_client.client import Event, MercuryClient
from mercury_client.errors import (
    MercuryAPIError,
    MercuryApprovalRequired,
    MercuryClarificationRequired,
    MercuryTimeoutError,
)


class MockGatewayHandler(http.server.BaseHTTPRequestHandler):
    received_headers: dict[str, str] = {}
    received_path: str = ""

    def do_GET(self):  # noqa: N802
        MockGatewayHandler.received_headers = {k.casefold(): v for k, v in self.headers.items()}
        MockGatewayHandler.received_path = self.path

        if self.path.startswith("/api/sessions/session-123"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"id":"session-123","title":"Test Session"}\n')
            return

        if self.path.startswith("/v1/runs/run-reconnect/events"):
            last_event_id = self.headers.get("Last-Event-ID")
            # If both Last-Event-ID and ?cursor= were sent, gateway rejects
            if last_event_id and "cursor=" in self.path:
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error":{"message":"Supply just one Last-Event-ID or cursor"}}\n')
                return

            if last_event_id == "terminal_cursor":
                self.send_response(204)
                self.end_headers()
                return

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if last_event_id == "cursor_1":
                # Reconnected after cursor_1
                payload = (
                    b"id: terminal_cursor\n"
                    b"event: run.completed\n"
                    b'data: {"status":"completed","output":"reconnected done"}\n\n'
                )
            else:
                payload = (
                    b"id: cursor_1\n"
                    b"event: run.started\n"
                    b'data: {"run_id":"run-reconnect"}\n\n'
                    b"id: terminal_cursor\n"
                    b"event: run.completed\n"
                    b'data: {"status":"completed","output":"reconnected done"}\n\n'
                )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-fast-terminal/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            payload = (
                b"id: c1\n"
                b"event: tool.started\n"
                b'data: {"tool":"terminal","tool_id":"term_call_1","arguments":"dir"}\n\n'
                b"id: c2\n"
                b"event: tool.completed\n"
                b'data: {"tool":"terminal","tool_id":"term_call_1","preview":"file.txt","error":false}\n\n'
                b"id: c3\n"
                b"event: run.completed\n"
                b'data: {"status":"completed","output":"fast terminal result"}\n\n'
            )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-fast-terminal"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"completed","output":"fast terminal result","receipt":{"status":"terminal"}}\n')
            return

        if self.path.startswith("/v1/runs/run-approval-stream/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            payload = (
                b"id: c1\n"
                b"event: run.started\n"
                b'data: {"run_id":"run-approval-stream"}\n\n'
                b"id: c2\n"
                b"event: approval.request\n"
                b'data: {"request_id":"prompt_app_1","execution_generation":1,"choices":["once","deny"],"tool_name":"terminal"}\n\n'
                b"id: c3\n"
                b"event: run.completed\n"
                b'data: {"status":"completed","output":"approval stream result"}\n\n'
            )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-approval-stream"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"completed","output":"approval stream result","receipt":{"status":"terminal"}}\n')
            return

        if self.path.startswith("/v1/runs/run-parked/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            payload = (
                b"id: p1\n"
                b"event: run.started\n"
                b'data: {"run_id":"run-parked"}\n\n'
                b"id: p2\n"
                b"event: run.parked\n"
                b'data: {"status":"parked","output":"","error":"owner parked this turn","receipt":{"status":"parked"}}\n\n'
            )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-parked"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            if not hasattr(MockGatewayHandler, "parked_polls"):
                MockGatewayHandler.parked_polls = 0
            MockGatewayHandler.parked_polls += 1
            if MockGatewayHandler.parked_polls == 1:
                self.wfile.write(b'{"status":"started","pending_controls":[]}\n')
            else:
                self.wfile.write(b'{"status":"parked","output":"","error":"owner parked this turn","receipt":{"status":"parked"},"pending_controls":[]}\n')
            return

        if self.path.startswith("/v1/runs/run-snapshot-approval/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            snapshot = (
                b"id: snap1\n"
                b"event: run.snapshot\n"
                b'data: {"run_id":"run-snapshot-approval","status":"waiting_for_approval","pending_controls":[{"kind":"approval","prompt_id":"snap_p1","request_id":"snap_p1","execution_generation":3,"choices":["once","deny"],"tool_name":"file"}],"output":"","receipt":{"status":"started"},"required":true}\n\n'
            )
            self.wfile.write(snapshot)
            self.wfile.flush()
            for _ in range(100):
                if getattr(MockGatewayHandler, "snapshot_approval_posts", 0) > 0:
                    break
                time.sleep(0.02)
            if getattr(MockGatewayHandler, "snapshot_approval_posts", 0) > 0:
                self.wfile.write(
                    b"id: snap2\n"
                    b"event: run.completed\n"
                    b'data: {"status":"completed","output":"snapshot approved","receipt":{"status":"terminal"}}\n\n'
                )
                self.wfile.flush()
            return

        if self.path.startswith("/v1/runs/run-snapshot-approval"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            if getattr(MockGatewayHandler, "snapshot_approval_posts", 0) > 0:
                self.wfile.write(b'{"status":"completed","output":"snapshot approved","receipt":{"status":"terminal"}}\n')
            else:
                self.wfile.write(b'{"status":"started","pending_controls":[]}\n')
            return

        if self.path.startswith("/v1/runs/run-timeout-ping/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            # Send keepalive pings indefinitely
            for _ in range(5):
                self.wfile.write(b": keepalive\n\n")
                self.wfile.flush()
                time.sleep(0.05)
            return

        if self.path.startswith("/v1/runs/run-timeout-ping"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"started","output":""}\n')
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


        if self.path.startswith("/v1/runs/run-poll-replay-approval/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            # Replays approval.request for p1
            payload = (
                b"id: c1\n"
                b"event: approval.request\n"
                b'data: {"request_id":"p1","execution_generation":1,"choices":["once","deny"],"tool_name":"terminal"}\n\n'
                b"id: c2\n"
                b"event: run.completed\n"
                b'data: {"status":"completed","output":"done after approval"}\n\n'
            )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-poll-replay-approval"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            # First poll reports waiting_for_approval for p1
            if not hasattr(MockGatewayHandler, "poll_app_count"):
                MockGatewayHandler.poll_app_count = 0
            MockGatewayHandler.poll_app_count += 1
            if MockGatewayHandler.poll_app_count == 1:
                self.wfile.write(b'{"status":"waiting_for_approval","pending_controls":[{"prompt_id":"p1","execution_generation":1,"tool_name":"terminal"}]}\n')
            else:
                self.wfile.write(b'{"status":"completed","output":"done after approval","receipt":{"status":"terminal"}}\n')
            return

        if self.path.startswith("/v1/runs/run-poll-replay-clarify/events"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            payload = (
                b"id: c1\n"
                b"event: clarify.request\n"
                b'data: {"request_id":"c1","execution_generation":1,"question":"Which color?"}\n\n'
                b"id: c2\n"
                b"event: run.completed\n"
                b'data: {"status":"completed","output":"done after clarify"}\n\n'
            )
            self.wfile.write(payload)
            return

        if self.path.startswith("/v1/runs/run-poll-replay-clarify"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            if not hasattr(MockGatewayHandler, "poll_clar_count"):
                MockGatewayHandler.poll_clar_count = 0
            MockGatewayHandler.poll_clar_count += 1
            if MockGatewayHandler.poll_clar_count == 1:
                self.wfile.write(b'{"status":"waiting_for_clarification","pending_controls":[{"request_id":"c1","execution_generation":1,"question":"Which color?"}]}\n')
            else:
                self.wfile.write(b'{"status":"completed","output":"done after clarify","receipt":{"status":"terminal"}}\n')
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

        if self.path.startswith("/v1/runs/run-reconnect/stop"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"ok"}\n')
            return


        if self.path.startswith("/v1/runs/run-snapshot-approval/approval"):
            if not hasattr(MockGatewayHandler, "snapshot_approval_posts"):
                MockGatewayHandler.snapshot_approval_posts = 0
            MockGatewayHandler.snapshot_approval_posts += 1
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"ok"}\n')
            return

        if self.path.startswith("/v1/runs/run-poll-replay-approval/approval"):
            if not hasattr(MockGatewayHandler, "approval_posts"):
                MockGatewayHandler.approval_posts = 0
            MockGatewayHandler.approval_posts += 1
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"ok"}\n')
            return

        if self.path.startswith("/v1/runs/run-poll-replay-clarify/clarify"):
            if not hasattr(MockGatewayHandler, "clarify_posts"):
                MockGatewayHandler.clarify_posts = 0
            MockGatewayHandler.clarify_posts += 1
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"ok"}\n')
            return

        if self.path.startswith("/v1/runs/run-approval-stream/approval"):
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"status":"ok"}\n')
            return

        if self.path.startswith("/v1/runs"):
            data = json.loads(body.decode("utf-8")) if body else {}
            inp = data.get("input", "")

            if "poll-replay-approval" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-poll-replay-approval","session_id":"s-1","admission_id":"a-1"}\n')
                return

            if "poll-replay-clarify" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-poll-replay-clarify","session_id":"s-1","admission_id":"a-1"}\n')
                return

            if "parked-stream" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-parked","session_id":"s-1","admission_id":"a-1"}\n')
                return

            if "snapshot-approval" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-snapshot-approval","session_id":"s-1","admission_id":"a-1"}\n')
                return

            if "fast-terminal" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-fast-terminal","session_id":"s-1","admission_id":"a-1"}\n')
                return
            if "approval-stream" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-approval-stream","session_id":"s-1","admission_id":"a-1"}\n')
                return
            if "timeout-ping" in inp:
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"run_id":"run-timeout-ping","session_id":"s-1","admission_id":"a-1"}\n')
                return

            self.send_response(202)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"run_id":"run-reconnect","session_id":"s-1","admission_id":"a-1"}\n')
            return

        self.send_response(404)
        self.end_headers()

    def log_message(self, fmt: str, *args: object) -> None:
        pass


class MockServer(http.server.ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        pass

class TestMercuryClient(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = MockServer(("127.0.0.1", 0), MockGatewayHandler)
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

    def test_reconnect_sends_only_last_event_id_and_handles_terminal_204(self):
        # 1. Reconnect with cursor_1: must send Last-Event-ID header and NO cursor in query string
        events = list(self.client.stream_events("run-reconnect", cursor="cursor_1"))
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0].id, "terminal_cursor")
        self.assertEqual(MockGatewayHandler.received_headers.get("last-event-id"), "cursor_1")
        self.assertNotIn("cursor=", MockGatewayHandler.received_path)

        # 2. Reconnect with terminal cursor: must receive 204 No Content and return gracefully
        events_terminal = list(self.client.stream_events("run-reconnect", cursor="terminal_cursor"))
        self.assertEqual(len(events_terminal), 0)

    def test_approval_arriving_during_stream_handled_without_deadlock(self):
        # When auto_approve=True, approval.request in stream is answered immediately
        turn = self.client.run_conversation(
            "approval-stream",
            auto_approve=True,
            timeout=5.0,
        )
        self.assertEqual(turn["status"], "completed")
        self.assertEqual(turn["final_response"], "approval stream result")

    def test_run_already_terminal_on_first_poll_retains_trajectory_events(self):
        # Fast terminal run produces full trajectory events
        turn = self.client.run_conversation(
            "fast-terminal",
            auto_approve=True,
            timeout=5.0,
        )
        self.assertEqual(turn["status"], "completed")
        self.assertEqual(turn["final_response"], "fast terminal result")
        event_names = [e.event for e in turn["events"]]
        self.assertIn("tool.started", event_names)
        self.assertIn("tool.completed", event_names)

    def test_timeout_during_keepalives_raises_timeout_error(self):
        with self.assertRaises(MercuryTimeoutError):
            self.client.run_conversation(
                "timeout-ping",
                auto_approve=True,
                timeout=0.1,
            )


    def test_poll_and_stream_replay_settles_approval_and_clarification_once(self):
        MockGatewayHandler.approval_posts = 0
        MockGatewayHandler.poll_app_count = 0
        app_callback_count = 0

        def on_app(prompt_id, gen, choices, tool_name=None):
            nonlocal app_callback_count
            app_callback_count += 1
            return "once"

        # Drive approval poll-then-stream replay
        turn_app = self.client.run_conversation(
            "poll-replay-approval",
            auto_approve=False,
            on_approval=on_app,
        )
        self.assertEqual(turn_app["status"], "completed")
        self.assertEqual(app_callback_count, 1, "on_approval must be called exactly once")
        self.assertEqual(MockGatewayHandler.approval_posts, 1, "respond_approval must be posted exactly once")

        # Drive clarification poll-then-stream replay
        MockGatewayHandler.clarify_posts = 0
        MockGatewayHandler.poll_clar_count = 0
        clar_callback_count = 0

        def on_clar(req_id, gen, question):
            nonlocal clar_callback_count
            clar_callback_count += 1
            return "Blue"

        turn_clar = self.client.run_conversation(
            "poll-replay-clarify",
            on_clarify=on_clar,
        )
        self.assertEqual(turn_clar["status"], "completed")
        self.assertEqual(clar_callback_count, 1, "on_clarify must be called exactly once")
        self.assertEqual(MockGatewayHandler.clarify_posts, 1, "respond_clarify must be posted exactly once")

    def test_parked_stream_settles_without_timeout(self):
        MockGatewayHandler.parked_polls = 0
        started = time.monotonic()
        turn = self.client.run_conversation("parked-stream", timeout=2.0)
        elapsed = time.monotonic() - started
        self.assertEqual(turn["status"], "parked")
        self.assertLess(elapsed, 1.5, f"parked stream hung for {elapsed:.2f}s")
        self.assertTrue(any(e.event == "run.parked" for e in turn["events"]))

    def test_snapshot_approval_is_settled_without_timeout(self):
        MockGatewayHandler.snapshot_approval_posts = 0
        callbacks = []

        def on_approval(prompt_id, gen, choices, tool_name=None):
            callbacks.append((prompt_id, gen, tool_name))
            return "once"

        started = time.monotonic()
        turn = self.client.run_conversation(
            "snapshot-approval",
            auto_approve=False,
            on_approval=on_approval,
            timeout=2.0,
        )
        elapsed = time.monotonic() - started
        self.assertEqual(turn["status"], "completed")
        self.assertEqual(turn["final_response"], "snapshot approved")
        self.assertLess(elapsed, 1.5, f"snapshot approval hung for {elapsed:.2f}s")
        self.assertEqual(callbacks, [("snap_p1", 3, "file")])
        self.assertEqual(MockGatewayHandler.snapshot_approval_posts, 1)



if __name__ == "__main__":
    unittest.main()
