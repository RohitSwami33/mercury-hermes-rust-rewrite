"""Unit tests for BatchRunner: duplicate prompts, changed input, retries, and interruptions."""
from __future__ import annotations

from pathlib import Path
import sys

CLIENT_ROOT = Path(__file__).resolve().parents[1]
if str(CLIENT_ROOT) not in sys.path:
    sys.path.insert(0, str(CLIENT_ROOT))

import json
import os
import tempfile
import unittest
from unittest.mock import MagicMock, patch

from mercury_client.batch import BatchRunner
from mercury_client.client import Event
from mercury_client.trajectory import build_trajectory, normalize_trajectory


from mercury_client.errors import MercuryConnectionError, MercuryRecoveryError


class ReplayingFakeGateway:
    """Mimics gateway Idempotency-Key replay for reserved keys."""

    def __init__(self, outcomes):
        self.outcomes = outcomes
        self.reserved = {}
        self.keys_seen = []
        self.executions = 0

    def __call__(self, prompt, auto_approve=False, idempotency_key=None, **kwargs):
        self.keys_seen.append(idempotency_key)
        if idempotency_key in self.reserved:
            return self.reserved[idempotency_key]
        self.executions += 1
        result = self.outcomes(prompt, self.executions)
        self.reserved[idempotency_key] = result
        return result


class TestBatchRunner(unittest.TestCase):
    def setUp(self):
        import os
        self._old_gateway_token = os.environ.get("MERCURY_GATEWAY_TOKEN")
        os.environ["MERCURY_GATEWAY_TOKEN"] = "fixture-token-1234567890abcdef"
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)

    def tearDown(self):
        import os
        if self._old_gateway_token is None:
            os.environ.pop("MERCURY_GATEWAY_TOKEN", None)
        else:
            os.environ["MERCURY_GATEWAY_TOKEN"] = self._old_gateway_token
        self.temp_dir.cleanup()

    def test_failed_retry_followed_by_success_keeps_success(self):
        dataset_file = self.root / "prompts.jsonl"
        dataset_file.write_text('{"prompt":"Retry prompt"}\n', encoding="utf-8")
        out_dir = self.root / "out_retry"

        # Attempt 1: Fails
        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "failed",
            "error": "Temporary provider glitch",
            "output": "",
            "events": [],
        })
        res1 = runner1.run()
        self.assertEqual(res1["failed_count"], 1)
        self.assertEqual(res1["completed_count"], 0)

        # Attempt 2: Succeeds on retry
        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Success on retry",
            "events": [],
        })
        res2 = runner2.run()
        self.assertEqual(res2["completed_count"], 1)
        self.assertEqual(res2["failed_count"], 0)

        # Verify trajectories.jsonl contains the SUCCESS, not the failure
        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 1)
        self.assertTrue(traj_lines[0]["completed"])
        self.assertEqual(traj_lines[0]["conversations"][-1]["value"], "Success on retry")
        self.assertNotIn("error", traj_lines[0])

    def test_changed_input_at_same_index_executes_new_prompt(self):
        dataset_file = self.root / "prompts_changed.jsonl"
        dataset_file.write_text('{"prompt":"Initial prompt"}\n', encoding="utf-8")
        out_dir = self.root / "out_changed"

        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Initial answer",
            "events": [],
        })
        runner1.run()

        # Now replace the prompt at index 0 in the dataset
        dataset_file.write_text('{"prompt":"Replaced prompt"}\n', encoding="utf-8")

        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Replaced answer",
            "events": [],
        })
        res2 = runner2.run()

        # Must execute the replaced prompt (not zero calls)
        self.assertEqual(runner2.client.run_conversation.call_count, 1)
        self.assertEqual(res2["completed_count"], 1)

        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 1)
        self.assertEqual(traj_lines[0]["conversations"][0]["value"], "Replaced prompt")
        self.assertEqual(traj_lines[0]["conversations"][-1]["value"], "Replaced answer")

    def test_duplicate_prompts_across_rows(self):
        dataset_file = self.root / "prompts_dup.jsonl"
        # Rows 0 and 1 have identical prompt text
        dataset_file.write_text('{"prompt":"Same question"}\n{"prompt":"Same question"}\n', encoding="utf-8")
        out_dir = self.root / "out_dup"

        runner = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Same answer",
            "events": [],
        })
        res = runner.run()

        # Both rows must be executed and recorded
        self.assertEqual(runner.client.run_conversation.call_count, 2)
        self.assertEqual(res["completed_count"], 2)

        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 2)
        self.assertEqual(traj_lines[0]["prompt_index"], 0)
        self.assertEqual(traj_lines[1]["prompt_index"], 1)

    def test_interruption_mid_batch_and_persisted_identity(self):
        dataset_file = self.root / "prompts_inter.jsonl"
        dataset_file.write_text('{"prompt":"Item 1"}\n{"prompt":"Item 2"}\n{"prompt":"Item 3"}\n', encoding="utf-8")
        out_dir = self.root / "out_inter"

        # Interrupt after item 1 in a batch of 3
        runner1 = BatchRunner(dataset_file=dataset_file, batch_size=3, output_dir=out_dir, interrupt_after=1, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Answer 1",
            "events": [],
            "run_id": "run-item-1",
        })
        res1 = runner1.run()
        self.assertTrue(res1["interrupted"])
        self.assertEqual(res1["completed_count"], 1)

        # Check admitted_runs persisted
        checkpoint = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        self.assertTrue(len(checkpoint.get("admitted_runs", {})) > 0)

        # Resume
        runner2 = BatchRunner(dataset_file=dataset_file, batch_size=3, output_dir=out_dir, resume=True, auto_approve=True)
        call_count = 0

        def mock_resume(prompt, **kwargs):
            nonlocal call_count
            call_count += 1
            return {
                "status": "completed",
                "output": f"Answer for {prompt}",
                "events": [],
                "run_id": f"run-{call_count}",
            }

        runner2.client.run_conversation = MagicMock(side_effect=mock_resume)
        res2 = runner2.run()

        # Items 2 and 3 executed (Item 1 was not re-executed)
        self.assertEqual(runner2.client.run_conversation.call_count, 2)
        self.assertEqual(res2["completed_count"], 3)
        self.assertFalse(res2["interrupted"])

        traj_lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(len(traj_lines), 3)

    def test_preserve_actual_tool_id_and_bounded_preview(self):
        mock_events = [
            Event(
                id="c1",
                event="tool.started",
                data={
                    "tool": "terminal",
                    "tool_id": "gateway_tool_call_789",
                    "preview": "bounded command preview",
                },
            ),
            Event(
                id="c2",
                event="tool.completed",
                data={
                    "tool": "terminal",
                    "tool_id": "gateway_tool_call_789",
                    "preview": "bounded result output",
                    "error": False,
                },
            ),
        ]
        traj = build_trajectory(
            prompt_index=0,
            prompt="Run command",
            events=mock_events,
            terminal_state={"status": "completed", "output": "Done"},
        )
        # Actual tool ID and bounded preview must be preserved
        tool_call = traj["conversations"][1]["tool_calls"][0]
        self.assertEqual(tool_call["id"], "gateway_tool_call_789")
        self.assertEqual(tool_call["function"]["arguments"], "bounded command preview")

        tool_msg = traj["conversations"][2]
        self.assertEqual(tool_msg["value"], "bounded result output")
        self.assertEqual(tool_msg["tool_id"], "gateway_tool_call_789")

        # After normalization, IDs are made deterministic
        norm = normalize_trajectory(traj)
        self.assertEqual(norm["conversations"][1]["tool_calls"][0]["id"], "call_0")
        self.assertEqual(norm["conversations"][2]["tool_id"], "call_0")


    def test_checkpoint_never_persists_token_and_resume_without_token_fails(self):
        dataset_file = self.root / "prompts_token_test.jsonl"
        dataset_file.write_text('{"prompt":"Secret token prompt"}\n', encoding="utf-8")
        out_dir = self.root / "out_token_test"
        secret_token = "secret-token-do-not-leak-1234567890abcdef"

        runner = BatchRunner(
            dataset_file=dataset_file,
            output_dir=out_dir,
            token=secret_token,
            auto_approve=True,
        )
        runner.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "Done",
            "events": [],
        })
        res = runner.run()
        self.assertEqual(res["completed_count"], 1)

        # 1. Assert NO file under output_dir contains the token
        for p in out_dir.rglob("*"):
            if p.is_file():
                file_text = p.read_text(encoding="utf-8")
                self.assertNotIn(secret_token, file_text, f"Token leaked in {p.name}")

        # 2. Start a resume without a token: assert it fails clearly instead of reading from checkpoint
        with tempfile.TemporaryDirectory() as empty_env_dir:
            import os
            old_env_token = os.environ.pop("MERCURY_GATEWAY_TOKEN", None)
            try:
                runner_no_token = BatchRunner(
                    dataset_file=dataset_file,
                    output_dir=out_dir,
                    resume=True,
                    token=None,
                    data_dir=empty_env_dir,
                )
                runner_no_token.client.token = None
                from mercury_client.errors import MercuryError
                with self.assertRaises(MercuryError) as cm:
                    runner_no_token.run()
                self.assertIn("token", str(cm.exception).lower())

                # 3. Legacy checkpoint JSON with a token is supplied in memory for the
                # first checkpoint read; the real atomic rewrite must scrub it on disk.
                checkpoint_path = out_dir / "checkpoint.json"
                legacy = json.loads(checkpoint_path.read_text(encoding="utf-8"))
                legacy["token"] = secret_token
                legacy["legacy_marker"] = "kept-through-atomic-migration"
                legacy_text = json.dumps(legacy, indent=2)
                checkpoint_reads = 0
                real_read_text = Path.read_text

                def read_legacy_once(path_self, *args, **kwargs):
                    nonlocal checkpoint_reads
                    if path_self == checkpoint_path:
                        checkpoint_reads += 1
                        if checkpoint_reads == 1:
                            return legacy_text
                    return real_read_text(path_self, *args, **kwargs)

                runner_migrate = BatchRunner(
                    dataset_file=dataset_file,
                    output_dir=out_dir,
                    resume=True,
                    token=None,
                    data_dir=empty_env_dir,
                )
                runner_migrate.client.token = None
                with patch.object(Path, "read_text", autospec=True, side_effect=read_legacy_once):
                    with self.assertRaises(MercuryError):
                        runner_migrate.run()
                self.assertEqual(checkpoint_reads, 1)
                saved_text = checkpoint_path.read_text(encoding="utf-8")
                saved = json.loads(saved_text)
                self.assertNotIn("token", saved)
                self.assertEqual(saved.get("legacy_marker"), "kept-through-atomic-migration")
                self.assertNotIn(secret_token, saved_text)
            finally:
                if old_env_token is not None:
                    os.environ["MERCURY_GATEWAY_TOKEN"] = old_env_token
    def test_terminal_failure_retry_uses_new_attempt_key_under_replay_fake(self):
        dataset_file = self.root / "prompts_replay_fail.jsonl"
        dataset_file.write_text('{"prompt":"Retry me"}\n', encoding="utf-8")
        out_dir = self.root / "out_replay_fail"

        def outcomes(prompt, execution):
            if execution == 1:
                return {"status": "failed", "error": "provider failed", "output": "", "events": []}
            return {"status": "completed", "output": "retry succeeded", "events": []}

        fake = ReplayingFakeGateway(outcomes)
        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(side_effect=fake)
        res1 = runner1.run()
        self.assertEqual(res1["failed_count"], 1)
        self.assertEqual(fake.executions, 1)

        ckpt1 = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        batch_id = ckpt1["batch_id"]
        row_key = next(iter(ckpt1["admitted_runs"]))
        self.assertEqual(ckpt1["admitted_runs"][row_key]["terminal"], True)
        self.assertEqual(ckpt1["admitted_runs"][row_key]["status"], "failed")

        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(side_effect=fake)
        res2 = runner2.run()
        self.assertEqual(res2["completed_count"], 1)
        self.assertEqual(res2["failed_count"], 0)
        self.assertEqual(len(fake.keys_seen), 2)
        self.assertNotEqual(fake.keys_seen[0], fake.keys_seen[1])
        self.assertEqual(fake.executions, 2)

        ckpt2 = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        self.assertEqual(ckpt2["batch_id"], batch_id)
        self.assertIn("-attempt-1", fake.keys_seen[1])

    def test_uncertain_outcome_reuses_attempt_key_and_durable_batch_identity(self):
        dataset_file = self.root / "prompts_uncertain.jsonl"
        dataset_file.write_text('{"prompt":"Recover me"}\n', encoding="utf-8")
        out_dir = self.root / "out_uncertain"

        reserved = {}
        keys_seen = []

        def fake(prompt, auto_approve=False, idempotency_key=None, **kwargs):
            keys_seen.append(idempotency_key)
            if idempotency_key not in reserved:
                reserved[idempotency_key] = {
                    "status": "completed",
                    "output": "recovered after uncertain",
                    "events": [],
                }
                raise MercuryConnectionError("connection dropped after admission")
            return reserved[idempotency_key]

        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(side_effect=fake)
        res1 = runner1.run()
        self.assertEqual(res1["failed_count"], 1)
        ckpt1 = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        batch_id = ckpt1["batch_id"]
        row_key = next(iter(ckpt1["admitted_runs"]))
        self.assertEqual(ckpt1["admitted_runs"][row_key]["terminal"], False)
        self.assertEqual(ckpt1["admitted_runs"][row_key]["uncertain"], True)

        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(side_effect=fake)
        res2 = runner2.run()
        self.assertEqual(res2["completed_count"], 1)
        self.assertEqual(len(keys_seen), 2)
        self.assertEqual(keys_seen[0], keys_seen[1])
        ckpt2 = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        self.assertEqual(ckpt2["batch_id"], batch_id)

    def test_separate_output_dirs_same_input_use_distinct_batch_identities(self):
        dataset_file = self.root / "prompts_separate.jsonl"
        dataset_file.write_text('{"prompt":"Same input"}\n', encoding="utf-8")
        out_a = self.root / "out_a"
        out_b = self.root / "out_b"

        def outcomes(prompt, execution):
            return {"status": "completed", "output": f"run-{execution}", "events": []}

        fake = ReplayingFakeGateway(outcomes)
        runner_a = BatchRunner(dataset_file=dataset_file, run_name="same_run", output_dir=out_a, auto_approve=True)
        runner_b = BatchRunner(dataset_file=dataset_file, run_name="same_run", output_dir=out_b, auto_approve=True)
        runner_a.client.run_conversation = MagicMock(side_effect=fake)
        runner_b.client.run_conversation = MagicMock(side_effect=fake)

        res_a = runner_a.run()
        res_b = runner_b.run()
        self.assertEqual(res_a["completed_count"], 1)
        self.assertEqual(res_b["completed_count"], 1)
        self.assertEqual(fake.executions, 2)
        self.assertNotEqual(fake.keys_seen[0], fake.keys_seen[1])

        ckpt_a = json.loads((out_a / "checkpoint.json").read_text(encoding="utf-8"))
        ckpt_b = json.loads((out_b / "checkpoint.json").read_text(encoding="utf-8"))
        self.assertNotEqual(ckpt_a["batch_id"], ckpt_b["batch_id"])
        lines_a = [json.loads(line) for line in (out_a / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        lines_b = [json.loads(line) for line in (out_b / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(lines_a[0]["conversations"][-1]["value"], "run-1")
        self.assertEqual(lines_b[0]["conversations"][-1]["value"], "run-2")

    def test_trajectory_does_not_count_tool_starts_as_provider_api_calls(self):
        events = [
            Event(id="1", event="tool.started", data={"tool": "terminal", "tool_id": "t1", "preview": "ls"}),
            Event(id="2", event="tool.completed", data={"tool": "terminal", "tool_id": "t1", "preview": "files", "error": False}),
        ]
        traj = build_trajectory(
            prompt_index=0,
            prompt="List files",
            events=events,
            terminal_state={"status": "completed", "output": "done"},
        )
        self.assertIsNone(traj["api_calls"])
        traj_with_usage = build_trajectory(
            prompt_index=0,
            prompt="List files",
            events=events,
            terminal_state={"status": "completed", "output": "done", "usage": {"api_calls": 2}},
        )
        self.assertEqual(traj_with_usage["api_calls"], 2)


    def test_reject_model_override_and_use_gateway_model_in_trajectory(self):
        dataset_file = self.root / "prompts_model.jsonl"
        dataset_file.write_text('{"prompt":"Hello"}\n', encoding="utf-8")
        out_dir = self.root / "out_model"

        with self.assertRaises(ValueError) as cm:
            BatchRunner(dataset_file=dataset_file, output_dir=out_dir, model="requested-model")
        self.assertIn("model", str(cm.exception).lower())

        runner = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "done",
            "events": [],
            "model": "gateway-batch-model",
        })
        res = runner.run()
        self.assertEqual(res["completed_count"], 1)
        lines = [json.loads(line) for line in (out_dir / "trajectories.jsonl").read_text(encoding="utf-8").strip().splitlines()]
        self.assertEqual(lines[0]["metadata"]["model"], "gateway-batch-model")


    def test_parked_and_interrupted_admissions_reuse_key_without_second_admission(self):
        for initial_status in ("parked", "interrupted"):
            with self.subTest(status=initial_status):
                dataset_file = self.root / f"prompts_{initial_status}.jsonl"
                dataset_file.write_text('{"prompt":"Resume admission"}\n', encoding="utf-8")
                out_dir = self.root / f"out_{initial_status}"
                reserved = {}
                keys_seen = []
                admissions = 0

                def fake(prompt, auto_approve=False, idempotency_key=None, **kwargs):
                    nonlocal admissions
                    keys_seen.append(idempotency_key)
                    if idempotency_key not in reserved:
                        admissions += 1
                        reserved[idempotency_key] = {
                            "status": initial_status,
                            "output": "",
                            "error": f"{initial_status} outcome",
                            "events": [],
                        }
                    return reserved[idempotency_key]

                runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
                runner1.client.run_conversation = MagicMock(side_effect=fake)
                runner1.run()
                ckpt1 = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
                row_key = next(iter(ckpt1["admitted_runs"]))
                self.assertEqual(ckpt1["admitted_runs"][row_key]["terminal"], False)
                self.assertEqual(ckpt1["admitted_runs"][row_key]["uncertain"], True)

                runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
                runner2.client.run_conversation = MagicMock(side_effect=fake)
                runner2.run()
                self.assertEqual(len(keys_seen), 2)
                self.assertEqual(keys_seen[0], keys_seen[1])
                self.assertEqual(admissions, 1)
                ckpt2 = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
                self.assertEqual(ckpt2["batch_id"], ckpt1["batch_id"])
                self.assertEqual(ckpt2["admitted_runs"][row_key]["idempotency_key"], keys_seen[0])

    def test_unreadable_checkpoint_stops_with_recovery_error_and_keeps_state(self):
        dataset_file = self.root / "prompts_corrupt.jsonl"
        dataset_file.write_text('{"prompt":"Persist me"}\n', encoding="utf-8")
        out_dir = self.root / "out_corrupt"

        runner1 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner1.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "done",
            "events": [],
        })
        runner1.run()

        checkpoint = out_dir / "checkpoint.json"
        valid_data = json.loads(checkpoint.read_text(encoding="utf-8"))
        original_batch_id = valid_data["batch_id"]
        truncated = checkpoint.read_bytes()[:40]
        checkpoint.write_bytes(truncated)

        runner2 = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, resume=True, auto_approve=True)
        runner2.client.run_conversation = MagicMock(side_effect=AssertionError("must not submit work with unreadable checkpoint"))
        with self.assertRaises(MercuryRecoveryError) as cm:
            runner2.run()
        self.assertIn("checkpoint", str(cm.exception).lower())
        self.assertIsNone(runner2.batch_id)
        self.assertEqual(checkpoint.read_bytes(), truncated)
        self.assertEqual(list(out_dir.glob(".checkpoint.json.*.tmp")), [])
        self.assertNotEqual(runner2.batch_id, original_batch_id)

    def test_checkpoint_replaced_atomically_without_leftover_temp_files(self):
        dataset_file = self.root / "prompts_atomic.jsonl"
        dataset_file.write_text('{"prompt":"Atomic"}\n', encoding="utf-8")
        out_dir = self.root / "out_atomic"
        runner = BatchRunner(dataset_file=dataset_file, output_dir=out_dir, auto_approve=True)
        runner.client.run_conversation = MagicMock(return_value={
            "status": "completed",
            "output": "done",
            "events": [],
        })
        with patch("mercury_client.batch.os.replace", wraps=os.replace) as replace_mock:
            runner.run()
        self.assertTrue(replace_mock.called)
        self.assertEqual(list(out_dir.glob(".checkpoint.json.*.tmp")), [])
        data = json.loads((out_dir / "checkpoint.json").read_text(encoding="utf-8"))
        self.assertEqual(data["batch_id"], runner.batch_id)


    def test_reject_max_turns_and_worker_overrides_before_creating_checkpoint(self):
        dataset_file = self.root / "prompts_bounds.jsonl"
        dataset_file.write_text('{"prompt":"Hello"}\n', encoding="utf-8")
        out_dir = self.root / "out_bounds"

        for kwargs, expected in (
            ({"max_turns": 1}, "max_turns"),
            ({"num_workers": 2}, "num_workers"),
        ):
            with self.subTest(kwargs=kwargs):
                with self.assertRaises(ValueError) as cm:
                    BatchRunner(dataset_file=dataset_file, output_dir=out_dir, **kwargs)
                self.assertIn(expected, str(cm.exception))
                self.assertFalse(out_dir.exists())

        import contextlib
        import io
        from mercury_client.batch import main as batch_main

        for flag, value, expected in (
            ("--max_turns", "1", "max_turns"),
            ("--num_workers", "2", "num_workers"),
        ):
            with self.subTest(flag=flag):
                with self.assertRaises(ValueError) as cm:
                    batch_main([
                        "--dataset_file", str(dataset_file),
                        "--output_dir", str(out_dir),
                        flag, value,
                    ])
                self.assertIn(expected, str(cm.exception))
                self.assertFalse(out_dir.exists())

        help_buffer = io.StringIO()
        with contextlib.redirect_stdout(help_buffer), self.assertRaises(SystemExit):
            batch_main(["--help"])
        help_text = help_buffer.getvalue()
        self.assertIn("Unsupported override", help_text)



if __name__ == "__main__":
    unittest.main()
