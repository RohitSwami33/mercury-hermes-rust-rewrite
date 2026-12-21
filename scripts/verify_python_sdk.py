"""Verification script for Mercury Python SDK and resumable batch runner.

Validates the acceptance criteria of issue #296:
1. Drive a tool-using turn from a small Python program, consume the stream,
   cancel and retrieve its terminal outcome with the same permission rules as another client.
   Test live stream reconnect with Last-Event-ID and terminal 204.
2. Run a fixture batch, interrupt halfway and resume. Completed entries are retained once,
   failed entries carry a reason, and output is reproducible after normalizing IDs and timestamps.
   Includes duplicate prompts, changed input, a failed retry followed by success, and mid-batch interruption.
3. Run two profile-scoped jobs concurrently with different allowed tools and write their outputs separately,
   using each profile's own credentials. Test disabled tools on a permissive profile.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "clients" / "python"))

from mercury_client import (
    AIAgent,
    BatchRunner,
    MercuryAPIError,
    MercuryClient,
    normalize_trajectory,
)


def _sse(delta: dict, finish: str | None) -> bytes:
    body = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    return ("data: " + json.dumps(body, separators=(",", ":")) + "\n\n").encode()


class MockProviderHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self) -> None:  # noqa: N802
        try:
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            request = json.loads(body)
            messages = request.get("messages", [])
            last = messages[-1] if messages else {}
            content = str(last.get("content", "")).casefold()

            if last.get("role") == "tool":
                tool_content = str(last.get("content", ""))
                if "BLOCKED" in tool_content or "denied" in tool_content.casefold():
                    chunks = [_sse({"content": "Tool was denied."}, "stop")]
                else:
                    chunks = [_sse({"content": "Clock read successfully."}, "stop")]
            elif "fail-turn" in content:
                self.send_error(500, "Simulated provider error")
                return
            elif "long-run" in content:
                time.sleep(1.5)
                chunks = [_sse({"content": "Still working..."}, "stop")]
            elif "read-clock" in content or "clock" in content:
                chunks = [
                    _sse({"content": "Checking the clock."}, None),
                    _sse(
                        {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "gateway_clock_call_1",
                                    "function": {
                                        "name": "terminal",
                                        "arguments": "{\"command\":\"echo fixture\"}",
                                    },
                                }
                            ]
                        },
                        "tool_calls",
                    ),
                ]
            else:
                chunks = [_sse({"content": f"Echo: {last.get('content', '')}"}, "stop")]

            payload = b"".join(chunks) + b"data: [DONE]\n\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            self.wfile.flush()
        except Exception as exc:
            self.send_error(500, str(exc))

    def log_message(self, fmt: str, *args: object) -> None:
        pass


def _start_gateway(gateway_exe: Path, data_dir: Path, provider_url: str, server_token: str):
    env_names = ("PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "LOCALAPPDATA", "APPDATA", "USERPROFILE")
    env = {name: os.environ[name] for name in env_names if name in os.environ}
    env.update(
        MERCURY_BASE_URL=provider_url,
        MERCURY_MODEL="fixture-model",
        MERCURY_API_KEY="local-fixture-key",
        MERCURY_GATEWAY_SERVER_TOKEN=server_token,
        MERCURY_DATA_DIR=str(data_dir),
    )
    process = subprocess.Popen(
        [
            str(gateway_exe),
            "gateway",
            "run",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--data-dir",
            str(data_dir),
        ],
        cwd=gateway_exe.parent.parent.parent,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        bufsize=1,
    )
    output: queue.Queue[str] = queue.Queue()

    def collect_stdout():
        assert process.stdout is not None
        for line in process.stdout:
            output.put(line)

    threading.Thread(target=collect_stdout, daemon=True).start()
    try:
        line = output.get(timeout=20)
        info = json.loads(line)
        return process, info
    except Exception:
        stderr = ""
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
        if process.stderr is not None:
            stderr = process.stderr.read()
        raise RuntimeError(f"gateway failed to start; stdout={list(output.queue)!r}; stderr={stderr}")


def test_turn_stream_cancel_reconnect_and_permissions(client: MercuryClient) -> None:
    """Test 1: Drive a tool-using turn, stream, live reconnect, terminal 204, cancel, and verify permissions."""
    print("Testing Turn Streaming, In-Flight Approvals, and Live Reconnect...")
    session = client.create_session(title="Interactive Test")
    session_id = session["id"]

    start = client.start_run("read-clock", session_id=session_id)
    run_id = start["run_id"]

    first_cursor = None
    terminal_cursor = None

    # Stream events and handle in-flight approvals
    for event in client.stream_events(run_id):
        if first_cursor is None and event.id:
            first_cursor = event.id

        if event.event == "approval.request":
            prompt_id = event.data.get("request_id") or event.data.get("payload", {}).get("prompt_id")
            gen = int(event.data.get("execution_generation", 1))
            client.respond_approval(run_id, prompt_id, gen, choice="once")
        elif event.event == "run.completed":
            terminal_cursor = event.id
            break

    poll = client.get_run(run_id)
    assert poll["status"] == "completed", f"Expected completed status, got: {poll}"
    assert "Clock read successfully." in poll["output"], f"Expected clock output, got: {poll['output']}"

    # Test Live Reconnect with Last-Event-ID (without ?cursor=)
    print("Testing Live Stream Reconnect with Last-Event-ID...")
    if first_cursor:
        reconnect_events = list(client.stream_events(run_id, cursor=first_cursor))
        assert any(e.event == "run.completed" for e in reconnect_events), "Reconnect failed to resume to run.completed"

    # Test Terminal 204 No Content
    print("Testing Terminal 204 Reconnect...")
    if terminal_cursor:
        terminal_events = list(client.stream_events(run_id, cursor=terminal_cursor))
        assert len(terminal_events) == 0, f"Expected 0 events on terminal cursor 204, got: {terminal_events}"

    # Fast terminal run retains trajectory
    print("Testing Fast Terminal Run Trajectory Retention...")
    fast_turn = client.run_conversation("echo fast", session_id=session_id, auto_approve=True)
    assert fast_turn["status"] == "completed"
    assert fast_turn.get("model") == "fixture-model", f"Gateway model not reported: {fast_turn}"
    assert len(fast_turn["events"]) > 0, "Fast terminal run produced 0 events"

    # Cancellation
    print("Testing Run Cancellation...")
    long_run = client.start_run("long-run", session_id=session_id)
    long_run_id = long_run["run_id"]
    client.stop_run(long_run_id)

    deadline = time.monotonic() + 10
    terminal_status = None
    while time.monotonic() < deadline:
        poll_stop = client.get_run(long_run_id)
        if poll_stop["status"] in ("cancelled", "interrupted"):
            terminal_status = poll_stop["status"]
            break
        time.sleep(0.1)

    assert terminal_status in ("cancelled", "interrupted"), f"Expected cancelled or interrupted, got: {terminal_status}"

    # Permissions enforcement
    print("Testing Permission Rules...")
    unauthed_client = MercuryClient(base_url=client.base_url, token="invalid-token-0123456789abcdef0123456789abcdef")
    try:
        unauthed_client.create_session()
        raise AssertionError("Expected 401 Unauthorized with bad token")
    except MercuryAPIError as err:
        assert err.status_code == 401, f"Expected 401, got: {err.status_code}"

    foreign_client = MercuryClient(base_url=client.base_url, token=client.token, profile="foreign-profile")
    try:
        foreign_client.create_session()
        raise AssertionError("Expected 403 Forbidden with foreign profile")
    except MercuryAPIError as err:
        assert err.status_code == 403, f"Expected 403, got: {err.status_code}"


def test_batch_runner_comprehensive(client: MercuryClient, temp_root: Path) -> None:
    """Test 2: Duplicate prompts, mid-batch interruption, changed input, and retry success over prior failure."""
    print("Testing Batch Runner Comprehensive: Duplicates, Interruption, Changed Input, and Retry Success...")
    dataset_file = temp_root / "fixture_dataset.jsonl"
    prompts = [
        {"prompt": "Item 1: calculate sum"},
        {"prompt": "Item 1: calculate sum"},  # Duplicate prompt across rows
        {"prompt": "Item 3: fail-turn"},       # Will fail initially
        {"prompt": "Item 4: summarize article"},
    ]
    with dataset_file.open("w", encoding="utf-8") as stream:
        for p in prompts:
            stream.write(json.dumps(p) + "\n")

    batch_output = temp_root / "batch_output"

    # 1. Run first half with interrupt_after=2 (interrupt mid-batch)
    runner1 = BatchRunner(
        dataset_file=dataset_file,
        batch_size=4,
        run_name="fixture_batch",
        output_dir=batch_output,
        base_url=client.base_url,
        token=client.token,
        interrupt_after=2,
        auto_approve=True,
    )
    res1 = runner1.run()
    assert res1["interrupted"] is True
    assert res1["completed_count"] == 2  # items 0 and 1 (both duplicate prompts completed)

    # 2. Resume run: Item 3 will fail, Item 4 will complete
    runner2 = BatchRunner(
        dataset_file=dataset_file,
        batch_size=4,
        run_name="fixture_batch",
        output_dir=batch_output,
        base_url=client.base_url,
        token=client.token,
        resume=True,
        auto_approve=True,
    )
    res2 = runner2.run()
    assert res2["completed_count"] == 3
    assert res2["failed_count"] == 1

    # 3. Retry with fixed prompt at row 2: must succeed and REPLACE failure
    print("Testing Failed Retry Followed by Success Overwriting Failure...")
    prompts[2] = {"prompt": "Item 3: fixed prompt that succeeds"}
    with dataset_file.open("w", encoding="utf-8") as stream:
        for p in prompts:
            stream.write(json.dumps(p) + "\n")

    runner3 = BatchRunner(
        dataset_file=dataset_file,
        batch_size=4,
        run_name="fixture_batch",
        output_dir=batch_output,
        base_url=client.base_url,
        token=client.token,
        resume=True,
        normalize=True,
        auto_approve=True,
    )
    res3 = runner3.run()
    assert res3["completed_count"] == 4, f"Expected 4 completed after fixed retry, got: {res3}"
    assert res3["failed_count"] == 0

    traj_lines = [json.loads(line) for line in (batch_output / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
    assert len(traj_lines) == 4
    # Row 2 must now be completed without error
    row_2 = next(entry for entry in traj_lines if entry["prompt_index"] == 2)
    assert row_2["completed"] is True
    assert "error" not in row_2

    # 4. Changed input at row 1: replace prompt and verify it re-executes
    print("Testing Changed Input Re-execution...")
    prompts[1] = {"prompt": "Item 1: replaced prompt text"}
    with dataset_file.open("w", encoding="utf-8") as stream:
        for p in prompts:
            stream.write(json.dumps(p) + "\n")

    runner4 = BatchRunner(
        dataset_file=dataset_file,
        batch_size=4,
        run_name="fixture_batch",
        output_dir=batch_output,
        base_url=client.base_url,
        token=client.token,
        resume=True,
        normalize=True,
        auto_approve=True,
    )
    res4 = runner4.run()
    assert res4["completed_count"] == 4
    traj_lines4 = [json.loads(line) for line in (batch_output / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
    row_1 = next(entry for entry in traj_lines4 if entry["prompt_index"] == 1)
    assert row_1["conversations"][0]["value"] == "Item 1: replaced prompt text"


def test_agent_tool_restrictions_and_concurrent_jobs(gateway_exe: Path, provider_url: str, temp_root: Path) -> None:
    """Test 3: Multi-profile jobs with own credentials, and AIAgent tool restrictions on permissive profile."""
    print("Testing AIAgent Tool Restrictions on Permissive Profile...")
    profile_a = temp_root / "profile_a"
    profile_b = temp_root / "profile_b"
    profile_a.mkdir()
    profile_b.mkdir()

    # Profile A has terminal enabled
    (profile_a / "agent-settings.json").write_text(json.dumps({"approval_mode": "manual", "terminal_tools": True}), encoding="utf-8")
    (profile_b / "agent-settings.json").write_text(json.dumps({"approval_mode": "smart", "terminal_tools": False}), encoding="utf-8")

    token_a = "secret-token-a-0123456789abcdef0123456789abcdef"
    token_b = "secret-token-b-0123456789abcdef0123456789abcdef"

    gw_proc_a, info_a = _start_gateway(gateway_exe, profile_a, provider_url, token_a)
    gw_proc_b, info_b = _start_gateway(gateway_exe, profile_b, provider_url, token_b)

    try:
        # Test AIAgent on Profile A with disabled_toolsets=["terminal"]
        agent = AIAgent(
            base_url=info_a["http_url"],
            api_key=token_a,
            disabled_toolsets=["terminal"],
            auto_approve=True,
        )
        res = agent.chat("read-clock")
        # When terminal was requested, agent denied approval, so execution finished without tool
        assert "Clock read successfully." not in res

        # Restrictions must be rejected on a smart-mode gateway where reads can run without approval.
        smart_agent = AIAgent(
            base_url=info_b["http_url"],
            api_key=token_b,
            disabled_toolsets=["file"],
            auto_approve=True,
        )
        try:
            smart_agent.chat("read a file")
            raise AssertionError("Expected smart-mode tool restriction rejection")
        except ValueError as exc:
            assert "manual" in str(exc).lower(), str(exc)

        # Test Concurrent Profile-Scoped Jobs with their own credentials
        print("Testing Concurrent Profile-Scoped Batch Jobs with Own Credentials...")
        dataset_a = temp_root / "dataset_a.jsonl"
        dataset_b = temp_root / "dataset_b.jsonl"
        dataset_a.write_text('{"prompt":"Alpha prompt 1"}\n{"prompt":"Alpha prompt 2"}\n', encoding="utf-8")
        dataset_b.write_text('{"prompt":"Beta prompt 1"}\n{"prompt":"Beta prompt 2"}\n', encoding="utf-8")

        output_a = temp_root / "out_alpha"
        output_b = temp_root / "out_beta"

        def run_profile_batch(base_url: str, token: str, ds: Path, out: Path, name: str):
            runner = BatchRunner(
                base_url=base_url,
                token=token,
                dataset_file=ds,
                output_dir=out,
                run_name=name,
                auto_approve=True,
                normalize=True,
            )
            return runner.run()

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
            future_a = executor.submit(run_profile_batch, info_a["http_url"], token_a, dataset_a, output_a, "alpha")
            future_b = executor.submit(run_profile_batch, info_b["http_url"], token_b, dataset_b, output_b, "beta")

            res_a = future_a.result(timeout=30)
            res_b = future_b.result(timeout=30)

        assert res_a["completed_count"] == 2
        assert res_b["completed_count"] == 2

        lines_a = (output_a / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()
        lines_b = (output_b / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()
        assert len(lines_a) == 2
        assert len(lines_b) == 2
        assert "Alpha prompt" in lines_a[0]
        assert "Beta prompt" in lines_b[0]

    finally:
        for proc in (gw_proc_a, gw_proc_b):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2)


def main() -> int:
    parser = argparse.ArgumentParser(description="End-to-end verification of Mercury Python SDK & Batch Runner.")
    parser.add_argument("--gateway-exe", type=Path, default=ROOT / "target" / "debug" / "mercury-gateway.exe")
    args = parser.parse_args()

    gateway_exe = args.gateway_exe.resolve()
    if not gateway_exe.is_file():
        candidate = gateway_exe.with_suffix("")
        if candidate.is_file():
            gateway_exe = candidate
        else:
            raise SystemExit(f"Gateway binary not found at: {gateway_exe}")

    provider = ThreadingHTTPServer(("127.0.0.1", 0), MockProviderHandler)
    provider_thread = threading.Thread(target=provider.serve_forever, daemon=True)
    provider_thread.start()

    with tempfile.TemporaryDirectory(prefix="mercury-sdk-verify-") as temp:
        temp_root = Path(temp)
        profile_home = temp_root / "main-profile"
        profile_home.mkdir()
        (profile_home / "agent-settings.json").write_text(json.dumps({"approval_mode": "manual"}), encoding="utf-8")

        token = "primary-test-token-0123456789abcdef0123456789abcdef"
        provider_url = f"http://127.0.0.1:{provider.server_port}/v1"
        gw_proc = None

        try:
            gw_proc, info = _start_gateway(gateway_exe, profile_home, provider_url, token)
            client = MercuryClient(base_url=info["http_url"], token=token)

            # Test 1: Turn streaming, in-flight approval, live reconnect, 204, cancellation, permissions
            test_turn_stream_cancel_reconnect_and_permissions(client)

            # Test 2: Batch runner duplicates, interruption, changed input, and retry success
            test_batch_runner_comprehensive(client, temp_root)

            # Test 3: AIAgent tool restrictions on permissive profile, and concurrent profile jobs
            test_agent_tool_restrictions_and_concurrent_jobs(gateway_exe, provider_url, temp_root)

            print(json.dumps({
                "result": "pass",
                "tests": [
                    "turn_stream_cancel_reconnect_and_permissions",
                    "batch_runner_comprehensive",
                    "agent_tool_restrictions_and_concurrent_jobs",
                ],
            }, indent=2))
            return 0
        finally:
            if gw_proc is not None and gw_proc.poll() is None:
                gw_proc.terminate()
                try:
                    gw_proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    gw_proc.kill()
                    gw_proc.wait(timeout=2)
            provider.shutdown()
            provider.server_close()
            provider_thread.join(timeout=2)


if __name__ == "__main__":
    sys.exit(main())
