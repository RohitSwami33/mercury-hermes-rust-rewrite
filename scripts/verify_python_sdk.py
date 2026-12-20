"""Verification script for Mercury Python SDK and resumable batch runner.

Validates the acceptance criteria of issue #296:
1. Drive a tool-using turn from a small Python program, consume the stream,
   cancel and retrieve its terminal outcome with the same permission rules as another client.
2. Run a fixture batch, interrupt halfway and resume. Completed entries are retained once,
   failed entries carry a reason, and output is reproducible after normalizing IDs and timestamps.
3. Run two profile-scoped jobs concurrently with different allowed tools and write their outputs separately.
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

# Ensure clients/python is on sys.path
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "clients" / "python"))

from mercury_client import (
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
                chunks = [_sse({"content": "Clock read successfully."}, "stop")]
            elif "fail-turn" in content:
                self.send_error(500, "Simulated provider error")
                return
            elif "long-run" in content:
                # Sleep briefly to allow client cancellation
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
                                    "id": "clock_call_1",
                                    "function": {
                                        "name": "get_current_time",
                                        "arguments": "{}",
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


def test_turn_stream_cancel_and_permissions(client: MercuryClient) -> None:
    """Test 1: Drive a tool-using turn, stream, cancel, and verify permissions."""
    print("Testing Turn Streaming and Tool Handling...")
    # 1. Drive tool-using turn
    session = client.create_session(title="Interactive Test")
    session_id = session["id"]

    start = client.start_run("read-clock", session_id=session_id)
    run_id = start["run_id"]

    tool_started_seen = False
    run_completed_seen = False

    for event in client.stream_events(run_id):
        if event.event == "tool.started":
            tool_started_seen = True
        elif event.event == "approval.request":
            prompt_id = event.data["request_id"]
            gen = event.data["execution_generation"]
            client.respond_approval(run_id, prompt_id, gen, choice="once")
        elif event.event == "run.completed":
            run_completed_seen = True
            break

    poll = client.get_run(run_id)
    assert poll["status"] == "completed", f"Expected completed status, got: {poll}"
    assert "Clock read successfully." in poll["output"], f"Expected clock output, got: {poll['output']}"
    assert tool_started_seen or poll.get("receipt", {}).get("status") == "terminal", "Tool execution was not observed"

    # 2. Cancellation
    print("Testing Run Cancellation...")
    long_run = client.start_run("long-run", session_id=session_id)
    long_run_id = long_run["run_id"]

    # Cancel immediately
    client.stop_run(long_run_id)

    # Poll until terminal outcome
    deadline = time.monotonic() + 10
    terminal_status = None
    while time.monotonic() < deadline:
        poll_stop = client.get_run(long_run_id)
        if poll_stop["status"] in ("cancelled", "interrupted"):
            terminal_status = poll_stop["status"]
            break
        time.sleep(0.1)

    assert terminal_status in ("cancelled", "interrupted"), f"Expected cancelled or interrupted, got: {terminal_status}"

    # 3. Permissions enforcement
    print("Testing Permission Rules...")
    # Bad token
    unauthed_client = MercuryClient(base_url=client.base_url, token="invalid-token-0123456789abcdef0123456789abcdef")
    try:
        unauthed_client.create_session()
        raise AssertionError("Expected 401 Unauthorized with bad token")
    except MercuryAPIError as err:
        assert err.status_code == 401, f"Expected 401, got: {err.status_code}"

    # Wrong profile query
    foreign_client = MercuryClient(base_url=client.base_url, token=client.token, profile="foreign-profile")
    try:
        foreign_client.create_session()
        raise AssertionError("Expected 403 Forbidden with foreign profile")
    except MercuryAPIError as err:
        assert err.status_code == 403, f"Expected 403, got: {err.status_code}"


def test_batch_runner_interrupt_resume_and_normalization(client: MercuryClient, temp_root: Path) -> None:
    """Test 2: Run a fixture batch, interrupt halfway, resume, verify retention and normalization."""
    print("Testing Batch Runner Interrupt, Resume, and Normalization...")
    dataset_file = temp_root / "fixture_dataset.jsonl"
    prompts = [
        {"prompt": "Item 1: calculate sum"},
        {"prompt": "Item 2: explain recursion"},
        {"prompt": "Item 3: fail-turn"},
        {"prompt": "Item 4: summarize article"},
    ]
    with dataset_file.open("w", encoding="utf-8") as stream:
        for p in prompts:
            stream.write(json.dumps(p) + "\n")

    batch_output = temp_root / "batch_output"

    # 1. Run first half with interrupt_after=2
    runner1 = BatchRunner(
        dataset_file=dataset_file,
        batch_size=2,
        run_name="fixture_batch",
        output_dir=batch_output,
        base_url=client.base_url,
        token=client.token,
        interrupt_after=2,
        auto_approve=True,
    )
    res1 = runner1.run()
    assert res1["interrupted"] is True, f"Expected interrupted=True, got: {res1}"
    assert res1["completed_count"] == 2, f"Expected 2 completed, got: {res1['completed_count']}"

    checkpoint_file = batch_output / "checkpoint.json"
    assert checkpoint_file.is_file(), "Checkpoint file missing after interrupt"
    checkpoint_data = json.loads(checkpoint_file.read_text(encoding="utf-8"))
    assert checkpoint_data["completed_indices"] == [0, 1]

    # 2. Resume run
    runner2 = BatchRunner(
        dataset_file=dataset_file,
        batch_size=2,
        run_name="fixture_batch",
        output_dir=batch_output,
        base_url=client.base_url,
        token=client.token,
        resume=True,
        normalize=True,
        auto_approve=True,
    )
    res2 = runner2.run()
    assert res2["interrupted"] is False, "Expected resume run to finish"
    assert res2["total_samples"] == 4
    assert res2["completed_count"] == 3  # items 0, 1, 3
    assert res2["failed_count"] == 1     # item 2 (fail-turn)

    # 3. Verify trajectories.jsonl deduplication and retention
    traj_file = batch_output / "trajectories.jsonl"
    assert traj_file.is_file(), "trajectories.jsonl missing"
    lines = [json.loads(line) for line in traj_file.read_text(encoding="utf-8").strip().splitlines()]
    assert len(lines) == 4, f"Expected 4 trajectory entries, got {len(lines)}"

    indices = [entry["prompt_index"] for entry in lines]
    assert indices == [0, 1, 2, 3], f"Indices not properly deduplicated/retained: {indices}"

    # Item 2 must carry failure reason
    failed_entry = next(entry for entry in lines if entry["prompt_index"] == 2)
    assert failed_entry["completed"] is False
    assert "error" in failed_entry and len(failed_entry["error"]) > 0, f"Failure reason missing: {failed_entry}"

    # Verify normalization reproducibility
    norm_copy = normalize_trajectory(lines[0])
    assert lines[0] == norm_copy, "Normalized output was not strictly deterministic"
    assert lines[0]["metadata"]["timestamp"] == "2026-01-01T00:00:00Z"


def test_concurrent_profile_jobs(gateway_exe: Path, provider_url: str, temp_root: Path) -> None:
    """Test 3: Run two profile-scoped jobs concurrently with different allowed tools and separate outputs."""
    print("Testing Concurrent Profile-Scoped Jobs with Different Toolsets...")
    profile_a = temp_root / "profile_a"
    profile_b = temp_root / "profile_b"
    profile_a.mkdir()
    profile_b.mkdir()

    # Profile A has terminal enabled, Profile B has terminal disabled
    (profile_a / "agent-settings.json").write_text('{"terminal_tools":true}\n', encoding="utf-8")
    (profile_b / "agent-settings.json").write_text('{"terminal_tools":false}\n', encoding="utf-8")

    token_a = "secret-token-a-0123456789abcdef0123456789abcdef"
    token_b = "secret-token-b-0123456789abcdef0123456789abcdef"

    gw_proc_a, info_a = _start_gateway(gateway_exe, profile_a, provider_url, token_a)
    gw_proc_b, info_b = _start_gateway(gateway_exe, profile_b, provider_url, token_b)

    try:
        client_a = MercuryClient(base_url=info_a["http_url"], token=token_a)
        client_b = MercuryClient(base_url=info_b["http_url"], token=token_b)

        # Verify tool restrictions differ
        tools_a = client_a.get_toolsets()
        tools_b = client_b.get_toolsets()

        term_a = next((t for t in tools_a if t["name"] == "terminal"), None)
        term_b = next((t for t in tools_b if t["name"] == "terminal"), None)

        assert term_a and term_a["enabled"] is True, f"Profile A terminal tool not enabled: {tools_a}"
        assert term_b and term_b["enabled"] is False, f"Profile B terminal tool not disabled: {tools_b}"

        # Create datasets for Job A and Job B
        dataset_a = temp_root / "dataset_a.jsonl"
        dataset_b = temp_root / "dataset_b.jsonl"
        dataset_a.write_text('{"prompt":"Alpha job prompt 1"}\n{"prompt":"Alpha job prompt 2"}\n', encoding="utf-8")
        dataset_b.write_text('{"prompt":"Beta job prompt 1"}\n{"prompt":"Beta job prompt 2"}\n', encoding="utf-8")

        output_a = temp_root / "out_alpha"
        output_b = temp_root / "out_beta"

        def run_profile_batch(ds: Path, out: Path, client: MercuryClient, name: str):
            runner = BatchRunner(
                dataset_file=ds,
                output_dir=out,
                base_url=client.base_url,
                token=client.token,
                run_name=name,
                normalize=True,
            )
            return runner.run()

        # Run both jobs concurrently
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
            future_a = executor.submit(run_profile_batch, dataset_a, output_a, client_a, "alpha")
            future_b = executor.submit(run_profile_batch, dataset_b, output_b, client_b, "beta")

            res_a = future_a.result(timeout=30)
            res_b = future_b.result(timeout=30)

        assert res_a["completed_count"] == 2
        assert res_b["completed_count"] == 2

        # Verify outputs were written separately
        assert (output_a / "trajectories.jsonl").is_file()
        assert (output_b / "trajectories.jsonl").is_file()
        lines_a = (output_a / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()
        lines_b = (output_b / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()
        assert len(lines_a) == 2
        assert len(lines_b) == 2
        assert "Alpha job prompt" in lines_a[0]
        assert "Beta job prompt" in lines_b[0]
        assert "Beta job prompt" not in lines_a[0]
        assert "Alpha job prompt" not in lines_b[0]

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
        # Fall back to non-.exe if on unix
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

        token = "primary-test-token-0123456789abcdef0123456789abcdef"
        provider_url = f"http://127.0.0.1:{provider.server_port}/v1"
        gw_proc = None

        try:
            gw_proc, info = _start_gateway(gateway_exe, profile_home, provider_url, token)
            client = MercuryClient(base_url=info["http_url"], token=token)

            # Test 1: Turn streaming, tool handling, cancellation, permissions
            test_turn_stream_cancel_and_permissions(client)

            # Test 2: Resumable batch, interruption, deduplication, error reasons, normalization
            test_batch_runner_interrupt_resume_and_normalization(client, temp_root)

            # Test 3: Concurrent profile-scoped jobs with different toolsets
            test_concurrent_profile_jobs(gateway_exe, provider_url, temp_root)

            print(json.dumps({
                "result": "pass",
                "tests": [
                    "turn_stream_cancel_and_permissions",
                    "batch_runner_interrupt_resume_and_normalization",
                    "concurrent_profile_jobs",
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
